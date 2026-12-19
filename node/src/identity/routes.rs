//! HTTP routes for identities: create one, list the caller's, and work with an identity's
//! chains - profile get/set, view rebuild, and the raw entry log.
//!
//! Everything under `/api/identity/{root}/...` is owner-gated for M1: the session's account must
//! own the identity. (Public serving of profiles is an M3/M4 concern, arriving with sync.)

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use ringtome_proto::crown::KeyStatus;
use serde::{Deserialize, Serialize};

use crate::auth::Session;
use crate::error::AppError;
use crate::record::imaol;
use crate::record::private;
use crate::record::store;
use crate::AppState;

/// Per-route request-body ceilings, from config. Two `usize`s that must not get swapped, so they
/// travel as named fields.
pub struct BodyLimits {
    /// Raw media uploads (pre-crunch) - the binary routes.
    pub upload: usize,
    /// Text/marquee document bodies (the distribution cap; text isn't crushed) - the JSON doc routes.
    pub document: usize,
}

pub fn router(limits: BodyLimits) -> Router<AppState> {
    Router::new()
        .route("/api/identity", post(create_handler))
        .route("/api/identity/roll", post(roll_handler))
        .route("/api/identity", get(list_handler))
        .route("/api/identity/{root}/detach", post(detach_handler))
        .route("/api/identity/{root}/profile", get(get_profile_handler).post(set_profile_handler))
        .route("/api/identity/{root}/rebuild", post(rebuild_handler))
        .route("/api/identity/{root}/entries", get(entries_handler))
        .route("/api/identity/{root}/keys", get(keys_handler))
        .route("/api/identity/{root}/peers", get(peers_handler))
        .route("/api/identity/{root}/docs/{doc_id}/publish", post(publish_handler))
        .route(
            "/api/identity/{root}/docs/{doc_id}/publish/drawing",
            post(publish_drawing_handler)
                .layer(axum::extract::DefaultBodyLimit::max(limits.upload)),
        )
        .route("/api/identity/{root}/books/{bucket}/rollout", post(book_rollout_handler))
        .route("/api/identity/{root}/books/{bucket}", delete(book_takedown_handler))
        .route("/api/identity/{root}/posts/{post_id}", delete(unpublish_handler))
        .route(
            "/api/identity/{root}/rebroadcasts",
            get(rebroadcasts_handler).post(rebroadcast_handler),
        )
        .route("/api/identity/{root}/rooms", get(rooms_handler))
        .route("/api/identity/{root}/ims/{other}", get(im_find_handler))
        .route(
            "/api/identity/{root}/rooms/{author}/{doc}",
            get(room_enter_handler).delete(room_leave_handler),
        )
        .route(
            "/api/identity/{root}/rooms/{author}/{doc}/messages",
            get(room_history_handler).post(room_say_handler),
        )
        .route("/api/identity/{root}/rooms/{author}/{doc}/sync", post(room_sync_handler))
        .route("/api/identity/{root}/rooms/{author}/{doc}/live", get(room_live_handler))
        .route("/api/identity/{root}/rooms/{author}/{doc}/chatters", get(room_chatters_handler))
        .route("/api/identity/{root}/rooms/search", get(room_search_handler))
        .route("/api/identity/{root}/rooms/{author}/{doc}/join", post(room_join_handler))
        .route(
            "/api/identity/{root}/rooms/{author}/{doc}/mutes/{who}",
            post(room_mute_handler).delete(room_unmute_handler),
        )
        .route(
            "/api/identity/{root}/rooms/{author}/{doc}/deputies/{who}",
            post(room_deputize_handler).delete(room_undeputize_handler),
        )
        .route(
            "/api/identity/{root}/rooms/{author}/{doc}/archive",
            post(room_archive_handler).delete(room_unarchive_handler),
        )
        .route(
            "/api/identity/{root}/public-annotations/{author}/{doc}",
            get(public_annotations_handler).put(public_annotation_put_handler),
        )
        .route(
            "/api/identity/{root}/public-annotations/{author}/{doc}/{key}/{value}",
            axum::routing::delete(public_annotation_delete_handler),
        )
        .route("/api/identity/{root}/popularity/{author}/{doc}", get(popularity_handler))
        .route("/api/identity/{root}/followers", get(followers_handler))
        .route("/api/identity/{root}/followers/list", get(followers_list_handler))
        .route("/api/identity/{root}/sync/status", get(sync_status_handler))
        .route("/api/identity/{root}/sync/held", get(sync_held_handler))
        .route("/api/identity/{root}/sync/report", get(sync_report_handler))
        .route("/api/identity/{root}/sync/repair", post(sync_repair_handler))
        .route("/api/identity/{root}/contacts", get(contacts_handler))
        .route("/api/identity/{root}/known-followers/{subject}", get(known_followers_handler))
        .route(
            "/api/identity/{root}/avatar",
            post(set_avatar_handler).layer(axum::extract::DefaultBodyLimit::max(limits.upload)),
        )
        .route(
            "/api/identity/{root}/banner",
            post(set_banner_handler)
                .delete(clear_banner_handler)
                .layer(axum::extract::DefaultBodyLimit::max(limits.upload)),
        )
        // M3: multi-node.
        .route("/api/identity/adopt/begin", post(adopt_begin_handler))
        .route("/api/identity/adopt/complete", post(adopt_complete_handler))
        .route("/api/identity/{root}/nodes", post(authorize_node_handler))
        .route("/api/identity/{root}/sync", post(sync_handler))
        .route("/api/identity/{root}/feed", get(feed_handler))
        .route("/api/identity/{root}/feed/labels", get(feed_labels_handler))
        .route("/api/identity/{root}/rss/feed", get(rss_feed_handler))
        .route("/api/identity/{root}/rss/feed/labels", get(rss_feed_labels_handler))
        .route("/api/identity/{root}/rss/{feed}/feed", get(rss_one_feed_handler))
        .route("/api/identity/{root}/rss/{feed}/feed/labels", get(rss_one_feed_labels_handler))
        .route("/api/identity/{root}/rss/{feed}/{item}/rebroadcast", post(rss_rebroadcast_handler))
        .route("/api/identity/{root}/groups/{group}/posts/{doc}", get(group_post_handler))
        .route("/api/identity/{root}/docs/copy", post(docs_copy_handler))
        .route("/api/identity/{root}/notifications", get(notifications_handler))
        // Web Push (webpush.rs): the node's public key, and this browser's subscription.
        .route("/api/identity/{root}/push", get(push_key_handler).post(push_subscribe_handler))
        .route("/api/identity/{root}/push/forget", post(push_forget_handler))
        // Exports (export.rs, plans/EXPORT.md): the persona as one zip, made in the background.
        .route(
            "/api/identity/{root}/export",
            get(crate::export::report_handler).post(crate::export::start_handler),
        )
        .route("/api/identity/{root}/export/download", get(crate::export::download_handler))
        // A notebook as an ePub (epub.rs).
        .route("/api/identity/{root}/buckets/{bucket}/epub", get(crate::epub::notebook_handler))
        // ...or as any of the downloads, the ePub among them (epub.rs `Kind`).
        .route(
            "/api/identity/{root}/buckets/{bucket}/download/{kind}",
            get(crate::epub::notebook_download_handler).post(crate::epub::notebook_part_handler),
        )
        .route("/api/identity/{root}/export/reveal", post(crate::export::reveal_handler))
        // Imports (import.rs): a zip streamed to disk under the node's own upload cap, so the
        // default body limit steps aside.
        .route(
            "/api/identity/{root}/import",
            get(crate::import::report_handler)
                .post(crate::import::start_handler)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/api/identity/{root}/push/test", post(push_test_handler))
        .route("/api/identity/{root}/serve", post(serve_handler))
        .route("/api/identity/{root}/keys/{target}/revoke", post(revoke_key_handler))
        // Private chains: the member-only KV + set store (encrypted at rest, synced only to the
        // identity's own nodes).
        // The implicit set: what this persona's friends vouch for, composed with their own
        // dials (edgegraph). Raw per-introducer rows - rollup and discounts are the UI's.
        .route("/api/identity/{root}/implicit", get(implicit_list_handler))
        // The People page's suggested shelf: the demand rollup filtered to landed mirrors,
        // bylines attached (speculative::suggested_for - "reading is not serving").
        .route("/api/identity/{root}/suggested", get(suggested_list_handler))
        .route("/api/identity/{root}/private/kv/{collection}", get(private_kv_list_handler))
        .route("/api/identity/{root}/private/kv/{collection}/{key}", put(private_kv_put_handler))
        .route(
            "/api/identity/{root}/private/set/{collection}",
            get(private_set_list_handler).post(private_set_add_handler),
        )
        .route(
            "/api/identity/{root}/private/set/{collection}/{element}",
            delete(private_set_remove_handler),
        )
        // Versioned documents (the notes app): headers on the notes chain, bodies in the file
        // layer, divergence kept - never LWW'd away.
        // Text/marquee document routes carry the whole body as JSON, so they lift the limit to the
        // ~10MB document cap (a novel-stuffer's ceiling); GET is unaffected, but a shared limit on
        // the method-router is harmless since reads have no body.
        .route(
            "/api/identity/{root}/docs",
            get(docs_list_handler)
                .post(docs_create_handler)
                .layer(DefaultBodyLimit::max(limits.document)),
        )
        .route(
            "/api/identity/{root}/docs/{doc_id}",
            get(docs_get_handler)
                .put(docs_save_handler)
                .delete(docs_delete_handler)
                .layer(DefaultBodyLimit::max(limits.document)),
        )
        // Rename without touching content: a media-safe retitle (a new version reusing the
        // head's blobs). The rename path for processed uploads; sound for text docs too.
        .route("/api/identity/{root}/docs/{doc_id}/title", patch(docs_retitle_handler))
        .route("/api/identity/{root}/docs/{doc_id}/relabel", post(docs_relabel_handler))
        // Pin a document to the top of its list (PUT) or release it (DELETE) - a doc-meta flag,
        // like delete but opposite in effect.
        .route("/api/identity/{root}/posts/{post_id}/replies", get(own_post_replies_handler))
        .route(
            "/api/identity/{root}/docs/{doc_id}/pin",
            put(pin_put_handler).delete(pin_delete_handler),
        )
        // Binary document bodies (images, etc.): metadata rides the query string, raw bytes ride
        // the request/response body - a webp can't live in a JSON string.
        // The binary upload routes carry raw media, so they lift the body limit to the pre-crunch
        // cap; every other route keeps Axum's small default, so a note-save can't be an abuse
        // vector. An upload past the cap is rejected with 413 before it's ever quarantined.
        .route(
            "/api/identity/{root}/docs/binary",
            post(docs_create_binary_handler).layer(DefaultBodyLimit::max(limits.upload)),
        )
        // Browser-pre-encoded video (the video-ingest intermediary contract): multipart `video`
        // (AV1-WebM or the fallback lane's APNG frames) + optional `audio` (the fallback's
        // separate Ogg Opus sidecar). Same 202/queue contract as the plain binary route.
        .route(
            "/api/identity/{root}/docs/binary/video",
            post(docs_create_video_handler).layer(DefaultBodyLimit::max(limits.upload)),
        )
        .route(
            "/api/identity/{root}/docs/{doc_id}/binary",
            put(docs_save_binary_handler).layer(DefaultBodyLimit::max(limits.upload)),
        )
        .route("/api/identity/{root}/docs/{doc_id}/body", get(docs_body_handler))
        // The same bytes under a decorative filename: a marquee embed target needs an
        // EXTENSION for the renderer's media-kind sniff (`![t](.../body/photo.avif)`); the
        // name is ignored, the response's real Content-Type (nosniff-pinned) is authoritative.
        .route("/api/identity/{root}/docs/{doc_id}/body/{filename}", get(docs_body_named_handler))
        // Choose a media document's thumbnail (2026-10-11): another document's (`{"from_doc"}`) or a
        // picture's bytes; DELETE goes back to the one it was made with.
        .route(
            "/api/identity/{root}/docs/{doc_id}/thumb",
            get(docs_thumb_handler)
                .put(docs_set_thumb_handler)
                .delete(docs_reset_thumb_handler)
                .layer(DefaultBodyLimit::max(limits.upload)),
        )
        // Many thumbnails in one round trip (2026-11-01): what a long list of pictures asks for as it
        // scrolls, rather than a request per tile.
        .route("/api/identity/{root}/docs/thumbs", post(docs_thumbs_handler))
        .route("/api/identity/{root}/docs/{doc_id}/preview", get(docs_preview_handler))
        // Media ingest progress: the owner's transcode queue for this identity.
        .route("/api/identity/{root}/ingest", get(docs_ingest_status_handler))
        // Rename a still-queued upload (the title is baked into the version at transcode).
        .route("/api/identity/{root}/ingest/{job_id}", patch(ingest_retitle_handler))
        // Annotations: private facts about documents - per-doc fields (LWW registers) and tags
        // (LWW set-elements) on the doc-meta chain, read/written through the store handle.
        .route("/api/identity/{root}/docs/{doc_id}/annotations", get(annotations_get_handler))
        .route(
            "/api/identity/{root}/docs/{doc_id}/annotations/fields/{field}",
            put(annotation_field_put_handler).delete(annotation_field_delete_handler),
        )
        .route(
            "/api/identity/{root}/docs/{doc_id}/annotations/tags/{tag}",
            put(annotation_tag_put_handler).delete(annotation_tag_delete_handler),
        )
        // The inverted read: this identity's documents currently carrying a tag, in the docs-list
        // per-doc shape. (`tagged` is a static segment, so it never shadows a 32-hex doc_id.)
        .route("/api/identity/{root}/docs/tagged/{tag}", get(docs_by_tag_handler))
        // Buckets: which project(s)/notebook(s) a document belongs to - the tag mechanism in
        // its own namespace, the axis search and tags are scoped to.
        .route(
            "/api/identity/{root}/docs/{doc_id}/buckets/{bucket}",
            put(bucket_put_handler).delete(bucket_delete_handler),
        )
        .route(
            "/api/identity/{root}/buckets",
            get(buckets_roster_handler).post(bucket_define_handler),
        )
        .route(
            "/api/identity/{root}/buckets/{bucket}",
            axum::routing::delete(bucket_undefine_handler),
        )
        .route(
            "/api/identity/{root}/buckets/{bucket}/rename",
            get(bucket_renaming_handler).post(bucket_rename_handler),
        )
        .route("/api/identity/{root}/docs/bucketed/{bucket}", get(docs_by_bucket_handler))
        // Taxonomies: user-defined ordered lists of document references on the doc-meta chain.
        // Rename/describe ride the annotations routes above (a taxonomy id is annotatable like
        // any doc id); membership and order live here.
        .route(
            "/api/identity/{root}/taxonomies",
            post(taxonomy_create_handler).get(taxonomies_list_handler),
        )
        .route(
            "/api/identity/{root}/taxonomies/{taxonomy_id}",
            get(taxonomy_get_handler).delete(taxonomy_delete_handler),
        )
        .route(
            "/api/identity/{root}/taxonomies/{taxonomy_id}/members/{doc_id}",
            put(taxonomy_member_put_handler).delete(taxonomy_member_delete_handler),
        )
        // The live cache (PROJECT_PLAN, The Browser Is a View): a read-only WebSocket that
        // streams the identity's view rows to the browser's Dexie mirror. Downstream only -
        // every mutation stays an HTTP POST above.
        .route("/api/identity/{root}/stream", get(stream_handler))
        // TEMPORARY debug surface (2026-07-25, field-testing the merge machinery): the whole
        // version DAG of one document, bodies included, owner-gated like everything else.
        // Slated for removal once the thorny-merge era ends.
        .route("/api/identity/{root}/docs/{doc_id}/debug", get(docs_debug_handler))
}

#[derive(Serialize)]
struct IdentityInfo {
    root_pubkey: String,
    created_at_ms: i64,
    /// This node's own standing in the persona's key tree ("active" | "retired" |
    /// "repudiated" | ...) - how a well-intentioned node discovers it has been let go, and
    /// what starts the UI's farewell.
    standing: &'static str,
}

impl IdentityInfo {
    fn new(i: super::Identity, standing: &'static str) -> Self {
        Self { root_pubkey: i.root_pubkey, created_at_ms: i.created_at_ms, standing }
    }
}

/// Identity creation response. `recovery_secret` appears here and **nowhere else, ever** - the
/// node does not keep it. The client owns the "put the spare key somewhere safe" ceremony.
#[derive(Serialize)]
struct CreatedIdentityInfo {
    root_pubkey: String,
    created_at_ms: i64,
    recovery_pubkey: String,
    recovery_secret: String,
    authorize_entry_hash: String,
}

#[derive(Serialize)]
struct RolledIdentity {
    root_pubkey: String,
}

/// POST `/api/identity/roll`: a candidate persona to look at before making one - its root
/// public key, from which the page draws its colour, picture and words. Asking again rolls
/// another and drops the last; nothing exists until `POST /api/identity` names the one kept.
async fn roll_handler(session: Session) -> Result<Json<RolledIdentity>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    Ok(Json(RolledIdentity { root_pubkey: super::roll(&session.account.id) }))
}

/// What `POST /api/identity` may say: the rolled candidate to make real. Nothing, or no body
/// at all, makes a persona of a fresh key.
#[derive(Deserialize, Default)]
struct CreateIdentity {
    root_pubkey: Option<String>,
}

/// Create a new identity owned by the logged-in account, minting its recovery key.
async fn create_handler(
    session: Session,
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Result<Json<CreatedIdentityInfo>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    let asked: CreateIdentity = if body.iter().all(u8::is_ascii_whitespace) {
        CreateIdentity::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| {
            AppError::BadRequest(crate::msg!(
                "identity.create-unreadable",
                "that isn't a way to ask for a persona"
            ))
        })?
    };
    // The persona they were shown, or none at all: a candidate this node no longer holds (it
    // restarted, or an hour passed) must not quietly become somebody with a different face.
    let chosen = match asked.root_pubkey.as_deref() {
        Some(root) => Some(super::take_candidate(&session.account.id, root).ok_or_else(|| {
            AppError::BadRequest(crate::msg!(
                "identity.candidate-gone",
                "that persona is no longer on offer, so roll again"
            ))
        })?),
        None => None,
    };
    let created = super::create(
        &state.node_db,
        &state.keystore,
        &state.user_dbs,
        &session.account.id,
        &crate::machines::node_name(&state.config.node_name),
        state.config.admin_persona,
        chosen,
    )
    .await?;
    // Participation implies locatability (the discoverability doctrine): a newborn identity
    // publishes its serving record now, not at some later "act of publication".
    super::serving::publish_best_effort(&state, &created.root_pubkey).await;
    // The people a new persona begins knowing (starters.rs: the built-in starters and the operator's
    // own list) and the sign-up group, when one is chosen (groups.rs) - only here, at creation.
    match store::open(&state, &session.account.id, &created.root_pubkey).await {
        Ok(data) => {
            crate::starters::seed(&state, &data, &created.root_pubkey).await;
            crate::groups::enroll(&state, &created.root_pubkey);
        }
        Err(e) => tracing::warn!(error = ?e, "could not open a new persona to seed its starters"),
    }
    Ok(Json(CreatedIdentityInfo {
        root_pubkey: created.root_pubkey,
        created_at_ms: created.created_at_ms,
        recovery_pubkey: created.recovery_pubkey,
        recovery_secret: created.recovery_secret,
        authorize_entry_hash: created.authorize_entry_hash,
    }))
}

/// List the identities owned by the logged-in account.
async fn list_handler(
    session: Session,
    State(state): State<AppState>,
) -> Result<Json<Vec<IdentityInfo>>, AppError> {
    let identities = super::list_for_account(&state.node_db, &session.account.id).await?;
    let mut out = Vec::with_capacity(identities.len());
    for identity in identities {
        let standing = super::standing(&state, &session.account.id, &identity.root_pubkey).await;
        out.push(IdentityInfo::new(identity, standing));
    }
    Ok(Json(out))
}

#[derive(Serialize)]
struct DetachResponse {
    detached: bool,
}

/// Unlink a persona from this account on THIS node - node-local, nothing signed or synced.
/// The farewell flow's last step (a revoked computer letting go), and the future
/// multi-persona "drop this one" action. Deliberately not standing-gated: a user may detach
/// a perfectly active persona from a node they no longer want agenting it.
async fn detach_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<DetachResponse>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    super::detach(&state.node_db, &session.account.id, &root).await?;
    Ok(Json(DetachResponse { detached: true }))
}

#[derive(Deserialize)]
struct SetProfileField {
    field: String,
    value: String,
}

#[derive(Serialize)]
struct SetProfileResponse {
    field: String,
    value: String,
    seq: u64,
    entry_hash: String,
}

/// Set one public-profile field: signs a `profile-set` entry onto the identity's profile chain
/// and folds it into the materialized view.
async fn set_profile_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<SetProfileField>,
) -> Result<Json<SetProfileResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.profile().set(&req.field, &req.value).await?;
    Ok(Json(SetProfileResponse {
        field: req.field,
        value: req.value,
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// The identity's materialized public profile.
async fn get_profile_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<Vec<imaol::ProfileField>>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    Ok(Json(data.profile().all().await?))
}

#[derive(Serialize)]
struct RebuildResponse {
    entries_replayed: u64,
}

/// Wipe the materialized views and rebuild them from the signed entries log, re-validating every
/// chain link. The views are caches; this proves it.
///
/// Local-test only, like the SQL passthrough: the *operation* has real production triggers
/// (view-schema migrations, repudiation/fork aftermath, corruption repair), but they all call
/// `imaol::rebuild_views` internally - this HTTP surface has no production caller until an
/// operator/admin surface exists, and it is deliberately non-transactional (readers mid-rebuild
/// see partial views; a failed rebuild leaves them wiped - loud by design for a debug tool).
/// When it returns as an admin action, it returns transactional.
async fn rebuild_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<RebuildResponse>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    if !state.config.local_test {
        // Uniform 404: on a production node this endpoint does not exist.
        return Err(AppError::NotFound(crate::msg!("identity.routes.not-found", "not found")));
    }
    super::require_owned(&state.node_db, &session.account.id, &root).await?;
    let db = state.user_dbs.held(&root).await.map_err(AppError::Internal)?;
    let entries_replayed = imaol::rebuild_views(&db).await?;
    Ok(Json(RebuildResponse { entries_replayed }))
}

#[derive(serde::Deserialize)]
struct EntriesQuery {
    /// Resume after this row - the previous page's `next`, spelled out as three params so the
    /// surface stays curl-able.
    after_author: Option<String>,
    after_service: Option<u32>,
    /// The chain's instance, hex, when the cursor sits on a per-instance chain.
    after_instance: Option<String>,
    after_seq: Option<u64>,
    limit: Option<u32>,
}

/// The raw entry log, hex-encoded - the debug surface (`ringtome inspect` eats the hex).
///
/// PAGED, and explicitly so: `more` says whether the log continues and `next` is the cursor to
/// continue from. It used to hand back every entry a persona had ever written, envelopes
/// included, which is a fine demo and a bad promise at the scale this system targets. Truncating
/// silently would be worse than either - an inspection tool that lies by omission is how you
/// spend an afternoon debugging the wrong thing.
async fn entries_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    axum::extract::Query(q): axum::extract::Query<EntriesQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    super::require_owned(&state.node_db, &session.account.id, &root).await?;
    let db = state.user_dbs.held(&root).await.map_err(AppError::Internal)?;
    let after = match (q.after_author, q.after_service, q.after_seq) {
        (Some(author), Some(service), Some(seq)) => Some(imaol::EntryCursor {
            author,
            service,
            instance: q.after_instance.filter(|i| !i.is_empty()),
            seq,
        }),
        _ => None,
    };
    let (items, more) =
        imaol::list_entries(&db, q.limit.unwrap_or(imaol::ENTRIES_PAGE), after.as_ref()).await?;
    let next = items.last().map(|e| imaol::EntryCursor {
        author: e.author.clone(),
        service: e.service,
        instance: e.instance.clone(),
        seq: e.seq,
    });
    Ok(Json(serde_json::json!({
        "items": items,
        "more": more,
        "next": if more { next } else { None },
    })))
}

/// Adoption codes travel as opaque strings (JSON today, QR clothing in M4).
#[derive(Serialize)]
struct CodeResponse {
    code: String,
}

#[derive(Deserialize)]
struct CodeRequest {
    code: String,
}

/// Step 1 (joining node): mint a leaf key, get the request code to carry to the granting node.
async fn adopt_begin_handler(
    session: Session,
    State(state): State<AppState>,
) -> Result<Json<CodeResponse>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    let request = super::adoption::begin(&state, &session.account.id).await?;
    let code = super::adoption::pack(&request)?;
    Ok(Json(CodeResponse { code }))
}

/// Step 2 (granting node): authorize the requesting node's leaf into the tree; returns the
/// grant code to carry back.
async fn authorize_node_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<CodeRequest>,
) -> Result<Json<GrantResponse>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    let request: super::adoption::RequestCode = super::adoption::unpack(&req.code, "request code")?;
    let (requester_endpoint, requester_addrs) =
        (request.endpoint_id.clone(), request.addrs.clone());
    let grant =
        super::adoption::authorize_node(&state, &session.account.id, &root, request).await?;

    // One-trip: try to hand the grant straight to the requester over the wire. Best-effort by
    // design - every failure (unreachable, timeout, refused) degrades identically to the
    // carried-code ceremony. The ack arrives only after the requester fully completed, so
    // `delivered: true` means the persona has already moved in.
    // 30 seconds, under any proxy's timeout (plans/SYNC_STATUS.md, step 7): a new computer since
    // 2026-10-07 acks within its own 15-second wait, and one on an older version - which synced its
    // whole persona before acking, and gave Curtis a 504 - now gets the carried code instead.
    let delivered = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        crate::net::adopt::deliver_grant(&state, &requester_endpoint, &requester_addrs, &grant),
    )
    .await
    {
        Ok(Ok(ack)) if ack.ok => true,
        Ok(Ok(ack)) => {
            tracing::info!(message = %ack.message, "grant delivery refused; falling back to code");
            false
        }
        Ok(Err(e)) => {
            tracing::info!("grant delivery failed; falling back to code: {e:#}");
            false
        }
        Err(_) => {
            tracing::info!("grant delivery timed out; falling back to code");
            false
        }
    };

    let code = super::adoption::pack(&grant)?;
    Ok(Json(GrantResponse { code, delivered }))
}

#[derive(Serialize)]
struct GrantResponse {
    /// The grant code - always present, so the carried-code ceremony survives as the fallback
    /// (and as what tests exercise directly).
    code: String,
    /// True when the grant was handed to the requester over the wire and it completed - the
    /// persona has already moved in; nobody needs to carry anything back.
    delivered: bool,
}

/// Step 3 (joining node): sync from the granter, verify our authorization, start agenting.
async fn adopt_complete_handler(
    session: Session,
    State(state): State<AppState>,
    Json(req): Json<CodeRequest>,
) -> Result<Json<IdentityInfo>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    let grant: super::adoption::GrantCode = super::adoption::unpack(&req.code, "grant code")?;
    let identity = super::adoption::complete(&state, &session.account.id, grant).await?;
    // The newborn device is locatable from its first breath (discoverability doctrine), and
    // immediately derives its peer view from the tree it just received - the ceremony's
    // pairwise knowledge is the seed, not the ceiling.
    super::serving::publish_best_effort(&state, &identity.root_pubkey).await;
    crate::net::sync::derive_peers_for(&state, &identity.root_pubkey).await;
    // A just-adopted leaf is Active by construction; no need to resolve the tree to say so.
    Ok(Json(IdentityInfo::new(identity, "active")))
}

/// Run a full exchange with every known peer of this identity. Per-peer failures are reported,
/// not fatal - an unreachable peer is a normal day on a p2p network.
///
/// In the background, waited on for `SYNC_WAIT` at most (plans/SYNC_STATUS.md, piece 1): done
/// inside it, the answer is every peer's result as before; still going, `202` and an empty list -
/// the exchanges carry on, and a large one is not a request a proxy will wait out.
async fn sync_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Response, AppError> {
    super::require_owned(&state.node_db, &session.account.id, &root).await?;
    // Asked for by a person: every pair starts afresh, a stuck one included (piece 7).
    state.sync_ledger.forgive(&root);
    crate::net::p2p::forget_dark();
    let peers =
        crate::net::sync::peers_for(&state.node_db, &root).await.map_err(AppError::Internal)?;
    let task_state = state.clone();
    let task_root = root.clone();
    let exchanges =
        tokio::spawn(
            async move { crate::net::sync::sync_peers(&task_state, &task_root, &peers).await },
        );
    match tokio::time::timeout(SYNC_WAIT, exchanges).await {
        Ok(Ok(results)) => Ok(Json(results.map_err(AppError::Internal)?).into_response()),
        Ok(Err(e)) => Err(AppError::Internal(anyhow::anyhow!("the sync task stopped: {e}"))),
        Err(_) => Ok((StatusCode::ACCEPTED, Json(Vec::<crate::net::sync::PeerSyncResult>::new()))
            .into_response()),
    }
}

/// How long `POST …/sync` waits for its exchanges before answering that they continue.
const SYNC_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Serialize)]
struct ServeResponse {
    served: bool,
}

#[derive(serde::Deserialize)]
struct FeedQuery {
    before_ms: Option<i64>,
    before_doc: Option<String>,
    /// A search (search.rs, 2026-09-07): the whole journal narrowed to the posts whose
    /// words say this, newest first, one deep page and no cursor.
    q: Option<String>,
    /// The selectivity dial's stop (2026-09-08): a search and the facets count only what
    /// the dial shows. The plain page ignores it - the browser applies the dial to the
    /// page it holds, as it always has.
    stop: Option<String>,
    /// `me=0`: leave the reader's own posts out (Curtis, 2026-09-27: the feed page's "me" chip,
    /// which the page leaves unpicked - and so sends this - by default). Absent, they are in, as
    /// they always were for any other caller.
    me: Option<String>,
    /// `sort=best` (PROJECT_PLAN's Scores and sort orders, slice 1): the reader's score, highest
    /// first, over the posts published inside `window` (day, week, month, year - a year when
    /// absent; there is no "ever"). `sort=hot` (slice 2): each post at its time plus an hour a
    /// like. Absent, the feed is chronological, as it always was.
    sort: Option<String>,
    window: Option<String>,
    /// A best or hot page's cursor: the `after` the previous page answered (score.rs `Rank`,
    /// `HotRank`).
    after: Option<String>,
}

/// Whether a feed or facets request wants the reader's own posts: yes, unless it says `me=0`.
fn wants_own(me: &Option<String>) -> crate::fanout::Own {
    crate::fanout::Own::from_param(me.as_deref())
}

#[derive(Deserialize, Default)]
struct LabelsQuery {
    stop: Option<String>,
    /// The listing's words, when it is being searched: the facets count what it shows.
    q: Option<String>,
    /// `me=0`: count without the reader's own posts, as the feed then shows them.
    me: Option<String>,
    /// A "best" window (score.rs `window_ms`): count only the posts it shows.
    window: Option<String>,
}

#[derive(Serialize)]
struct FeedItem {
    /// A followed feed's item (feedreader.rs, plans/RSS.md): its feed, which the card wears where
    /// a post wears its author, and the item's own address. The author is spelled `rss:<feed>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    feed: Option<crate::feedreader::FeedCard>,
    /// The group it was posted to (plans/GROUPS.md; ONE_FEED.md): its words and pictures are behind
    /// the group's own door, and it is never shared out.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<GroupCard>,
    /// A public post a public group counts as its own (plans/PUBLIC_GROUPS.md): the card says
    /// "(Cheese Group)" beside its author. The post is still theirs, in public.
    #[serde(skip_serializing_if = "Option::is_none")]
    as_group: Option<AsGroupCard>,
    /// Your own group post's draft (hex), so its card can edit it as a public post's card does -
    /// whose draft the mirror's `published_as` finds, and a group post's doesn't carry.
    #[serde(skip_serializing_if = "Option::is_none")]
    group_draft: Option<String>,
    /// Hot's lift (PROJECT_PLAN's Scores and sort orders, slice 2): this reader's score for the
    /// post reached two whole likes, and the card takes its top emphasis. A flag, never the score.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    lifted: bool,
    author: String,
    doc_id: String,
    title: String,
    /// The list a sealed post of YOUR OWN is for (PROJECT_PLAN's Contact tags, ruling 4):
    /// the contact tag, or absent for everyone you trust - and absent on anyone else's
    /// post, whose audience is the author's private business.
    #[serde(skip_serializing_if = "Option::is_none")]
    audience: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    published_ms: i64,
    updated_ms: i64,
    arrived_ms: i64,
    /// The author turned off rebroadcast and comment (PROJECT_PLAN's Post visibility); the card hides those
    /// affordances. Absent when open, so older clients change nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    settled: bool,
    /// The author shares the body with trusted readers only (PROJECT_PLAN's Post visibility slice 2): the
    /// card says why a body will not arrive. Absent when open.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    trusted_only: bool,
    /// Sealed "people I trust, and onward" (Contact tags, ruling 7): the card keeps its
    /// share button, and says so. Absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    onward: bool,
    /// The author's claimed date (PUBLISH.md), when one was claimed - so the card can wear a
    /// backdated stamp differently. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    dated_ms: Option<i64>,
    /// When the post was actually written down (the header's genesis); absent when the row
    /// came from a fragment, which knows none.
    #[serde(skip_serializing_if = "Option::is_none")]
    minted_ms: Option<i64>,
    /// The reader wrote this one themselves.
    mine: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    author_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author_avatar: Option<String>,
    /// Who shared this into the feed, when it arrived by rebroadcast rather than by a follow.
    /// Absent on the ordinary case, so a client that knows nothing about sharing renders every
    /// row exactly as it did before.
    #[serde(skip_serializing_if = "Option::is_none")]
    via: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    via_name: Option<String>,
    /// The sharer's avatar, so the chip beside their name shows a face rather than an
    /// identicon. From the same byline cache as the author's - one lookup, both people.
    #[serde(skip_serializing_if = "Option::is_none")]
    via_avatar: Option<String>,
    /// Everyone ELSE the reader follows who also passed this along - `via` excluded, since it
    /// leads the line, and capped at `fanout::VIA_OTHERS_CAP` because a list is a payload.
    /// Most recently shared first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    via_others: Vec<Sharer>,
    /// How many people the reader follows shared this, `via` included - **exact**, even when
    /// `via_others` was capped, so "and 200 others" stays sayable. Absent unless more than one
    /// person shared it, which keeps the ordinary single-sharer row byte-identical to before.
    #[serde(skip_serializing_if = "Option::is_none")]
    via_count: Option<usize>,
    /// The introducer whose vouch journaled this row speculatively (PROJECT_PLAN's Discovery, slice 2) -
    /// mutually exclusive with `via`, absent on every real row so old clients render
    /// unchanged. The name rides beside it for the byline, same discipline as the sharer's.
    #[serde(skip_serializing_if = "Option::is_none")]
    suggested_via: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggested_via_name: Option<String>,
    /// The demand rollup's discounted band for this author, read-time joined - the slider's
    /// `path` provenance rung. Absent on real rows and on suggested rows whose demand has
    /// since receded (which the slider treats as the weakest path, honestly).
    #[serde(skip_serializing_if = "Option::is_none")]
    suggested_level: Option<String>,
    /// How many replies this node THINKS the post has (`replies::known_counts`) - the
    /// foot line's number, honest-partial like the thread it summarizes. Absent when
    /// zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    replies: Option<i64>,
    /// This post is a REPLY, and this is its parent - the quote-card's whole payload
    /// (PROJECT_PLAN's Replies slice 3). From the node's replies memo, so it is exactly as partial as
    /// the thread view: a reply whose link this node never verified renders as an ordinary
    /// post, honestly. Absent on every non-reply so old clients render unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<ReplyCard>,
    /// The thread's ROOT, when this reply sits deeper than depth one - absent when the
    /// parent IS the root, so a depth-one reply carries one card, not the same card
    /// twice (Curtis, 2026-08-28).
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_root: Option<ReplyCard>,
    /// Every label this node knows on the post (PROJECT_PLAN's Public annotations, slice 2): the author's own
    /// first, then others' with the annotator's byline. All of them - the reader's display
    /// register decides at the client which annotators render.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    annotations: Vec<AnnotationCard>,
}

#[derive(Serialize)]
struct AnnotationCard {
    annotator: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    annotator_name: Option<String>,
    key: String,
    value: String,
}

/// A reply row's parent, dressed for the mini-card: the link always, the trimmings when the
/// reader's own journal or the byline cache happens to know them.
#[derive(Serialize)]
struct ReplyCard {
    author: String,
    doc_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    published_ms: Option<i64>,
}

/// One of the other people who passed a document along, dressed like the lead sharer so the
/// client renders them with the same widget rather than a second, thinner one.
#[derive(Serialize)]
struct Sharer {
    root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    avatar: Option<String>,
}

/// The kind of each journal row (search.rs KINDS): a followed feed's item by its format, a share
/// by its via, a book by its format, a reply by its link, a post otherwise. One links read for the whole set.
async fn feed_kinds(
    state: &AppState,
    rows: &[crate::fanout::FeedRow],
) -> Result<Vec<&'static str>, AppError> {
    let pairs: Vec<(String, String)> =
        rows.iter().map(|r| (r.author_root.clone(), r.doc_id.clone())).collect();
    let links =
        crate::replies::links_for(&state.node_db, &pairs).await.map_err(AppError::Internal)?;
    Ok(rows
        .iter()
        .map(|r| {
            if r.format.as_deref() == Some("rss") {
                "rss"
            } else if r.via_root.is_some() {
                "rebroadcast"
            } else if r.format.as_deref() == Some("book") {
                "book"
            } else if r.format.as_deref() == Some("room") {
                "room"
            } else if links.contains_key(&(r.author_root.clone(), r.doc_id.clone())) {
                "reply"
            } else {
                "post"
            }
        })
        .collect())
}

/// The journal rows this reader may see: a trusted-only post stays unless the author
/// publishes trust for the reader (or is the reader). Shared by the page and the facets.
pub(crate) async fn readable_feed_rows(
    state: &AppState,
    root: &str,
    rows: Vec<crate::fanout::FeedRow>,
) -> Vec<crate::fanout::FeedRow> {
    // A sealed reply to a sealed parent wears the PARENT's seal (PROJECT_PLAN's Replies under
    // the author's seal): the parent's author is the one whose trust opens it. One links
    // read for the sealed rows names their parents.
    let sealed_pairs: Vec<(String, String)> = rows
        .iter()
        .filter(|r| r.trusted_only)
        .map(|r| (r.author_root.clone(), r.doc_id.clone()))
        .collect();
    let links = if sealed_pairs.is_empty() {
        Default::default()
    } else {
        crate::replies::links_for(&state.node_db, &sealed_pairs).await.unwrap_or_default()
    };
    let mut trusted_here: std::collections::HashMap<(String, String, String), bool> =
        Default::default();
    let mut keep = Vec::with_capacity(rows.len());
    for r in rows {
        if !r.trusted_only {
            keep.push(r);
            continue;
        }
        let mut holder = r.author_root.clone();
        let mut key_doc = r.doc_id.clone();
        if let Some(l) = links.get(&(r.author_root.clone(), r.doc_id.clone())) {
            let (pa, pd) = &l.parent;
            if let Ok(Ok(pd)) = hex::decode(pd).map(|b| <[u8; 16]>::try_from(b.as_slice())) {
                if crate::idface::sealed_here(state, pa, &pd).await == Some(true) {
                    holder = pa.clone();
                    key_doc = hex::encode(pd);
                }
            }
        }
        if holder == root {
            keep.push(r);
            continue;
        }
        // The one gate (`seal_admits`), once per (holder, key document, sharer); a key this
        // node was refused hides the row too (Contact tags, ruling 4). The sharer who
        // brought the row is the gate's hint: on an onward post their trust admits the
        // reader (ruling 7).
        let at = (holder.clone(), key_doc.clone(), r.via_root.clone().unwrap_or_default());
        let ok = match trusted_here.get(&at) {
            Some(v) => *v,
            None => {
                let v = crate::idface::seal_lists(state, &at.0, &at.1, root, r.via_root.as_deref())
                    .await;
                trusted_here.insert(at, v);
                v
            }
        };
        if ok {
            keep.push(r);
        }
    }
    keep
}

// ---------------------------------------------------------------------------------------------
// Rooms (CHAT.md, slice 1): the rooms a persona may see, and the room's door.

/// The private register that remembers the rooms this persona entered by link (CHAT.md,
/// ruling 7: "rooms joined by link" beside the ones its feed and followed shelves show).
/// Key `<author>:<doc>`, value a JSON note with when; an empty value is a room left
/// (ruling 9: leaving is a first-class, local act).
const ROOMS_JOINED: &str = "rooms";

/// The private register of what this persona has SEEN of each room (Curtis, 2026-09-18):
/// key `<author>:<doc>`, value the stamp of the newest message read - written by the room
/// page, synced to the persona's every computer on the private chain, so a room is bold
/// where it is unread and nowhere else.
const ROOMS_SEEN: &str = "rooms_seen";

/// The private register of the rooms this persona keeps at the top of their chats (Curtis,
/// 2026-12-08: "keeping it at the top of the list of chats - even if it's a group chat, or an
/// IM"): key `<author>:<doc>`, value `1` pinned and `0` no longer, on the private chain like
/// `rooms_seen`, so a pin holds on every computer.
const ROOMS_PINNED: &str = "rooms_pinned";

#[derive(serde::Serialize)]
struct RoomItem {
    author: String,
    doc_id: String,
    /// The room's name - empty for a sealed room, whose title travels with its words
    /// (the body door hands it to whoever may have them).
    title: String,
    published_ms: i64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    trusted_only: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    onward: bool,
    /// Who shared it into the feed, when it came that way.
    #[serde(skip_serializing_if = "Option::is_none")]
    via: Option<String>,
    /// This persona's own room.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    mine: bool,
    /// Entered by link and not left.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    joined: bool,
    /// Left (Curtis, 2026-09-19): listed beneath the active rooms, never bold, not synced,
    /// until rejoined.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    left: bool,
    /// The creator's own labels on the room post (Curtis, 2026-09-19): what the room is
    /// about, said as public annotations and read back through the seal like any label.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    /// Closed (CHAT.md, ruling 10): the settled wish on the room post - the record stands,
    /// nobody says more.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    closed: bool,
    /// When the room last heard a message, as this node holds it; absent when silent.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_ms: Option<i64>,
    /// The newest stamp this persona has read here (the `rooms_seen` register); absent when
    /// never.
    #[serde(skip_serializing_if = "Option::is_none")]
    seen_ms: Option<i64>,
    /// Something was said here since this persona last looked.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unread: bool,
    /// Kept at the top of this persona's chats (`rooms_pinned`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    author_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author_avatar: Option<String>,
    /// A private chat (CHAT.md, ruling 12): a room sealed to one other person. The column
    /// files these on their own shelf and titles them with the other person's name.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    im: bool,
    /// Who the other person is, when this is an IM: the room's author, or - in one's own
    /// room - the one person the seal admits.
    #[serde(skip_serializing_if = "Option::is_none")]
    other: Option<String>,
    /// A chat somebody this persona has no relationship with opened (Curtis, 2026-09-20):
    /// a REQUEST, which sits in its own pile, rings nothing and syncs nothing until it is
    /// accepted. Saying something in it, or pressing accept, is the acceptance.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    request: bool,
    /// A group's room (plans/GROUP_ROOMS.md): which group, and what it's called - the column
    /// files these under their group.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    group_name: Option<String>,
    /// The group's standing room, its #general.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    standing: bool,
}

/// The rooms this persona entered by link and has not left: `(author_hex, doc_hex)`.
/// The `rooms` register's rows, split by standing (Curtis, 2026-09-19): a room entered and
/// still in (`joined_ms`), and a room left (`left_ms`) - kept on the register rather than
/// dropped, so the column can list what was left beneath what is active, and a look at a
/// left room does not quietly rejoin it.
async fn rooms_by_standing(
    data: &store::Store,
) -> Result<(Vec<(String, String)>, Vec<(String, String)>), AppError> {
    let (rows, _) = data.private_registers(ROOMS_JOINED).all().await?;
    let mut joined = Vec::new();
    let mut left = Vec::new();
    for r in rows {
        if r.value.trim().is_empty() {
            continue;
        }
        let Some((author, doc)) = r.key.split_once(':') else { continue };
        if author.len() != 64 || doc.len() != 32 {
            continue;
        }
        let is_left = serde_json::from_str::<serde_json::Value>(&r.value)
            .ok()
            .is_some_and(|v| v.get("left_ms").is_some());
        if is_left {
            left.push((author.to_string(), doc.to_string()));
        } else {
            joined.push((author.to_string(), doc.to_string()));
        }
    }
    Ok((joined, left))
}

async fn joined_rooms(data: &store::Store) -> Result<Vec<(String, String)>, AppError> {
    Ok(rooms_by_standing(data).await?.0)
}

/// GET `/api/identity/{root}/ims/{other}` - the private chat with this person, if there
/// already is one (CHAT.md, ruling 12): one chat per pair, whichever of the two opened it,
/// so the button on somebody's page lands in the conversation already going rather than
/// minting a second one beside it. Answers `{author, doc_id}`, or 404 when there is none -
/// the client then mints the room, which is the one act this door does not do.
async fn im_find_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, other)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    hex_fixed::<32>(&other, "persona root")?;
    if other == root {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-private-chat-needs-two",
            "a private chat needs two people"
        )));
    }
    // Mine first: my own IM rooms, whose one member is them. The audience memo is this
    // node's own, which is why my side is the cheap side to ask.
    for p in crate::record::documents::public_rooms(data.db()).await? {
        let doc_hex = hex::encode(p.doc_id);
        if crate::chat::im_other(&state, &root, &root, &p.doc_id).await.as_deref()
            == Some(other.as_str())
        {
            return Ok(Json(serde_json::json!({ "author": root, "doc_id": doc_hex })));
        }
    }
    // Then theirs, addressed to me: the chat they opened with me, as my inbox holds it - which
    // is how it reaches a persona that does not follow them (2026-09-25: a trusted, unfollowed
    // opener's chat was missed here, and "chat with them" minted a second chat for the pair).
    if let Some((author, doc)) =
        ims_addressed_to(&state, &data, &root).await?.into_iter().find(|(a, _)| *a == other)
    {
        return Ok(Json(serde_json::json!({ "author": author, "doc_id": doc })));
    }
    // Then theirs by any other road: a room of theirs, marked an IM, that this persona can see
    // at all - an IM is sealed to one person, so seeing it IS being the other half of it.
    let rooms = crate::fanout::JournalFilter {
        formats: &["room"],
        ..crate::fanout::JournalFilter::feed(&root)
    };
    let rows = crate::fanout::journal_all(&state.node_db, &rooms)
        .await
        .map_err(AppError::Internal)?
        .into_iter()
        .filter(|r| r.author_root == other)
        .collect();
    // Through the feed's own gate, as the chats column reads it: a room this persona could
    // not open is not their chat, and landing them in a refusal would be worse than minting
    // one of their own.
    let mut theirs: Vec<String> =
        readable_feed_rows(&state, &root, rows).await.into_iter().map(|r| r.doc_id).collect();
    let (joined, left) = rooms_by_standing(&data).await?;
    theirs.extend(joined.into_iter().chain(left).filter(|(a, _)| *a == other).map(|(_, d)| d));
    theirs.dedup();
    for doc_hex in theirs {
        let Ok(Ok(doc)) = hex::decode(&doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
            continue;
        };
        if !crate::chat::is_im(&state, &other, &doc).await {
            continue;
        }
        return Ok(Json(serde_json::json!({ "author": other, "doc_id": doc_hex })));
    }
    Err(AppError::NotFound(crate::msg!(
        "identity.routes.no-private-chat-with-them-yet",
        "no private chat with them yet"
    )))
}

/// The private chats somebody opened WITH this persona (CHAT.md, ruling 12), as they reach it:
/// a room mention in its inbox - the IM's auto-mention of its one member - naming an IM room
/// this node holds the header of. No feed carries them (the opener need not be followed), so
/// this is their only road, and three readers share it (2026-09-25): the chats column, the
/// find-or-open that must never mint a second chat for a pair, and the chat badge, which counts
/// the ones that are not requests. Before it was shared, only the column read this road - a
/// trusted, unfollowed opener's chat listed for its member but did not ring, and the member's
/// "chat with them" minted a duplicate.
pub(crate) async fn ims_addressed_to(
    state: &AppState,
    data: &store::Store,
    root: &str,
) -> Result<Vec<(String, String)>, AppError> {
    let mut out: Vec<(String, String)> = Vec::new();
    for n in data.inbox().page(200).await? {
        if n.kind != crate::notifications::KIND_ROOM_MENTION {
            continue;
        }
        let (Some(doc), Some(author)) = (n.doc_id.clone(), n.detail.clone()) else { continue };
        if author.len() != 64
            || doc.len() != 32
            || author == root
            || out.contains(&(author.clone(), doc.clone()))
        {
            continue;
        }
        let Some(h) = held_public_header(state, &author, &doc).await? else { continue };
        if h.format != Some(ringtome_proto::registry::doc_format::ROOM) || !h.im {
            continue;
        }
        out.push((author, doc));
    }
    Ok(out)
}

/// How long the chats list waits on the key lane before it answers (Curtis, 2026-10-30: "it feels
/// like the whole chat application is waiting for something to sync"). The asks used to run one
/// after another inside the request, eight seconds an endpoint, and a transport failure memoed
/// nothing - so a private chat whose other side was offline held every load of the list, its
/// thirty-second refresh and every window focus included. Now they run at once, the list waits
/// this long for them, and one still out finishes on its own: its key, once had, is remembered
/// (`fetch_key`), so the next load lists the room off the memo.
const IM_KEY_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
/// A room whose key the lane couldn't reach anyone for is not asked again for this long. A
/// refusal is the lane's own memo (`postkeys::refused`); this is "nobody answered".
const IM_KEY_RETRY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// What this node is asking, or asked and couldn't reach anyone for: (author, doc, viewer) to the
/// moment the ask ended without a key, `None` while it is out.
type ImKeyAsks = std::collections::HashMap<(String, String, String), Option<std::time::Instant>>;
static IM_KEY_ASKS: std::sync::LazyLock<std::sync::Mutex<ImKeyAsks>> =
    std::sync::LazyLock::new(Default::default);

/// The private chats among `rows` whose key the lane gave `viewer` within [`IM_KEY_WAIT`]: each
/// asked in its own task, at most one ask per room at a time, and a room nobody could answer for
/// left alone for [`IM_KEY_RETRY`].
async fn ims_keyed(
    state: &AppState,
    viewer: &str,
    rows: Vec<(crate::fanout::FeedRow, [u8; 16])>,
) -> Vec<crate::fanout::FeedRow> {
    let deadline = tokio::time::Instant::now() + IM_KEY_WAIT;
    let mut asks = Vec::new();
    for (r, doc) in rows {
        let key = (r.author_root.clone(), r.doc_id.clone(), viewer.to_string());
        {
            let mut out = IM_KEY_ASKS.lock().unwrap_or_else(|e| e.into_inner());
            match out.get(&key) {
                Some(None) => continue,
                Some(Some(failed)) if failed.elapsed() < IM_KEY_RETRY => continue,
                _ => {}
            }
            out.insert(key.clone(), None);
        }
        let state = state.clone();
        let viewer = viewer.to_string();
        let via = r.via_root.clone();
        let author = r.author_root.clone();
        asks.push((
            r,
            tokio::spawn(async move {
                let got = crate::idface::key_for(&state, &author, &doc, &viewer, via.as_deref())
                    .await
                    .is_some();
                let mut out = IM_KEY_ASKS.lock().unwrap_or_else(|e| e.into_inner());
                if got {
                    out.remove(&key);
                } else {
                    out.insert(key, Some(std::time::Instant::now()));
                }
                got
            }),
        ));
    }
    let mut keyed = Vec::new();
    for (r, ask) in asks {
        if let Ok(Ok(true)) = tokio::time::timeout_at(deadline, ask).await {
            keyed.push(r);
        }
    }
    keyed
}

/// GET `/api/identity/{root}/rooms` - every room this persona may see (CHAT.md, ruling 7):
/// its own, the ones its feed carries (a followed author's, or a share), and the ones it
/// entered by link. One row per room, newest first; a room the feed's gate would hide is
/// not listed.
async fn rooms_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let mut seen: std::collections::HashSet<(String, String)> = Default::default();
    let mut items: Vec<RoomItem> = Vec::new();
    // My own rooms, off my own shelf.
    for p in crate::record::documents::public_rooms(data.db()).await? {
        let doc_hex = hex::encode(p.doc_id);
        seen.insert((root.clone(), doc_hex.clone()));
        items.push(RoomItem {
            author: root.clone(),
            doc_id: doc_hex,
            title: p.title.clone(),
            published_ms: p.display_ms(),
            trusted_only: p.trusted_only,
            onward: p.onward,
            via: None,
            mine: true,
            joined: false,
            left: false,
            tags: Vec::new(),
            closed: p.settled,
            author_name: None,
            author_avatar: None,
            latest_ms: None,
            seen_ms: None,
            unread: false,
            pinned: false,
            im: false,
            other: None,
            request: false,
            group: None,
            group_name: None,
            standing: false,
        });
    }
    // The rooms my feed carries, through the feed's own gate.
    let rooms = crate::fanout::JournalFilter {
        formats: &["room"],
        ..crate::fanout::JournalFilter::feed(&root)
    };
    let rows: Vec<crate::fanout::FeedRow> =
        crate::fanout::journal_all(&state.node_db, &rooms).await.map_err(AppError::Internal)?;
    let mut readable = readable_feed_rows(&state, &root, rows.clone()).await;
    // A private chat is judged the way its DOOR judges it (Curtis, 2026-09-20, having
    // opened a chat the other side never saw): the author's node is the only one that
    // knows an audience of one, so the gate's "no" here may only mean "this computer has
    // not asked yet" - or that it asked in the moment between the post being syncable and
    // its audience being noted, and is sitting on a ten-minute refusal. So for the room
    // rows this reader could not judge, and only those the header marks an IM, the key
    // lane is asked once; the lane's own refusal memo is what keeps "once" honest.
    let judged: std::collections::HashSet<String> =
        readable.iter().map(|r| r.doc_id.clone()).collect();
    let mut unjudged = Vec::new();
    for r in rows {
        if judged.contains(&r.doc_id) {
            continue;
        }
        let Ok(Ok(doc)) = hex::decode(&r.doc_id).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
            continue;
        };
        if !crate::chat::is_im(&state, &r.author_root, &doc).await {
            continue;
        }
        if crate::postkeys::refused(&state.node_db, &r.author_root, &r.doc_id, &root)
            .await
            .unwrap_or(false)
        {
            continue;
        }
        unjudged.push((r, doc));
    }
    readable.extend(ims_keyed(&state, &root, unjudged).await);
    for r in readable {
        // A group's room is listed with its group, below.
        if r.group.is_some() {
            continue;
        }
        if !seen.insert((r.author_root.clone(), r.doc_id.clone())) {
            continue;
        }
        items.push(RoomItem {
            author: r.author_root,
            doc_id: r.doc_id,
            title: r.title,
            published_ms: r.published_ms,
            trusted_only: r.trusted_only,
            onward: r.onward,
            via: r.via_root,
            mine: false,
            joined: false,
            left: false,
            tags: Vec::new(),
            closed: r.settled,
            author_name: None,
            author_avatar: None,
            latest_ms: None,
            seen_ms: None,
            unread: false,
            pinned: false,
            im: false,
            other: None,
            request: false,
            group: None,
            group_name: None,
            standing: false,
        });
    }
    // The rooms I entered by link - still in, or left (Curtis, 2026-09-19).
    let (joined, left) = rooms_by_standing(&data).await?;
    // Every room of every group I'm in (plans/GROUP_ROOMS.md): in each from the start, as a
    // member is in the group's page, unless I left it.
    for g in crate::roster::rooms_for(&state, &root).await.map_err(AppError::Internal)? {
        let is_left = left.iter().any(|(a, d)| *a == g.author && *d == g.doc);
        seen.insert((g.author.clone(), g.doc.clone()));
        items.push(RoomItem {
            mine: g.author == root,
            author: g.author,
            doc_id: g.doc,
            title: g.header.title.clone(),
            published_ms: g.header.genesis_ms.unwrap_or(0),
            trusted_only: false,
            onward: false,
            via: None,
            joined: !is_left,
            left: is_left,
            tags: Vec::new(),
            closed: g.header.settled,
            author_name: None,
            author_avatar: None,
            latest_ms: None,
            seen_ms: None,
            unread: false,
            pinned: false,
            im: false,
            other: None,
            request: false,
            group: Some(g.group),
            group_name: Some(g.group_name),
            standing: g.standing,
        });
    }
    for (author, doc, is_left) in joined
        .into_iter()
        .map(|(a, d)| (a, d, false))
        .chain(left.into_iter().map(|(a, d)| (a, d, true)))
    {
        let Some(h) = held_public_header(&state, &author, &doc).await? else { continue };
        if h.format != Some(ringtome_proto::registry::doc_format::ROOM) {
            continue;
        }
        if seen.contains(&(author.clone(), doc.clone())) {
            if let Some(item) = items.iter_mut().find(|i| i.author == author && i.doc_id == doc) {
                item.joined = !is_left;
                item.left = is_left;
            }
            continue;
        }
        seen.insert((author.clone(), doc.clone()));
        items.push(RoomItem {
            author,
            doc_id: doc,
            title: h.title.clone(),
            published_ms: h.genesis_ms.unwrap_or(0),
            trusted_only: h.trusted_only,
            onward: h.onward,
            via: None,
            mine: false,
            joined: !is_left,
            left: is_left,
            tags: Vec::new(),
            closed: h.settled,
            author_name: None,
            author_avatar: None,
            latest_ms: None,
            seen_ms: None,
            unread: false,
            pinned: false,
            im: false,
            other: None,
            request: false,
            group: None,
            group_name: None,
            standing: false,
        });
    }
    // Every tag the room wears (Curtis, 2026-09-20), one lookup: the creator's word about
    // their own room first, then everyone else's, because a label is a claim under a name
    // and the name is the safeguard - the display register's rule, which the post card has
    // followed since 2026-08-31 and the chats column now follows too. A blocked annotator
    // shows nowhere, and the block stays home: it is read here off this reader's own ledger.
    // A sealed room's labels open for a reader the seal admits and stay shut for everyone
    // else, as every label does.
    let pairs: Vec<(String, String)> =
        items.iter().map(|i| (i.author.clone(), i.doc_id.clone())).collect();
    let labels = crate::annotations::for_posts(&state, &pairs, Some(&root))
        .await
        .map_err(AppError::Internal)?;
    let blocked: std::collections::HashSet<String> = data
        .contacts()
        .await?
        .into_iter()
        .filter(|(_, facts)| facts.get("blocked").map(String::as_str) == Some("yes"))
        .map(|(root, _)| root)
        .collect();
    for item in items.iter_mut() {
        if let Some(known) = labels.get(&(item.author.clone(), item.doc_id.clone())) {
            let mut said: Vec<&crate::annotations::KnownAnnotation> = known
                .iter()
                .filter(|a| a.key == "tag" && !blocked.contains(&a.annotator))
                .collect();
            // The creator's first, in the order they said them; everyone else's after, by
            // the word, so a room reads as its own before it reads as other people's.
            said.sort_by_key(|a| (a.annotator != item.author, a.value.clone()));
            for a in said {
                if !item.tags.contains(&a.value) {
                    item.tags.push(a.value.clone());
                }
            }
        }
    }
    // The chats somebody opened WITH this persona, which no feed carries (Curtis,
    // 2026-09-20): a chat from a stranger reaches the inbox as a room mention and nothing
    // else - they are not followed, so no chain of theirs is pulled - and the column lists
    // it from there. Whether it is a request or an ordinary chat is decided below.
    for (author, doc) in ims_addressed_to(&state, &data, &root).await? {
        if seen.contains(&(author.clone(), doc.clone())) {
            continue;
        }
        let Some(h) = held_public_header(&state, &author, &doc).await? else { continue };
        seen.insert((author.clone(), doc.clone()));
        items.push(RoomItem {
            author,
            doc_id: doc,
            title: h.title.clone(),
            published_ms: h.genesis_ms.unwrap_or(0),
            trusted_only: h.trusted_only,
            onward: h.onward,
            via: None,
            mine: false,
            joined: false,
            left: false,
            tags: Vec::new(),
            closed: h.settled,
            author_name: None,
            author_avatar: None,
            latest_ms: None,
            seen_ms: None,
            unread: false,
            pinned: false,
            im: false,
            other: None,
            request: false,
            group: None,
            group_name: None,
            standing: false,
        });
    }
    // The private chats (CHAT.md, ruling 12): which rooms are a pair's, and who the other
    // person is - the room's author when it is theirs, the one person the seal admits when
    // it is this persona's own. The column needs both to file and to title them.
    for item in items.iter_mut() {
        let Ok(Ok(doc)) = hex::decode(&item.doc_id).map(|b| <[u8; 16]>::try_from(b.as_slice()))
        else {
            continue;
        };
        if let Some(other) = crate::chat::im_other(&state, &root, &item.author, &doc).await {
            item.im = true;
            // A chat from somebody this persona has no relationship with is a REQUEST
            // (Curtis, 2026-09-20): the bell's own word for a stranger - nobody whose
            // chains we pull - and it holds until the chat is accepted, which joining is.
            item.request = !item.mine && !item.joined && !placed(&data, &other).await?;
            item.other = Some(other);
        }
    }
    // Bylines, one lookup for everyone named.
    let authors: Vec<String> = items.iter().map(|i| i.author.clone()).collect();
    let bylines =
        crate::profiles::bylines(&state.node_db, &authors).await.map_err(AppError::Internal)?;
    for item in items.iter_mut() {
        if let Some(b) = bylines.get(&item.author) {
            item.author_name = b.name.clone();
            item.author_avatar = b.avatar.clone();
        }
    }
    // What each room last heard, and what this persona last read of it (Curtis, 2026-09-18):
    // the column sorts by the newest word and bolds what was said since the last look.
    let listed: Vec<(String, String)> =
        items.iter().map(|i| (i.author.clone(), i.doc_id.clone())).collect();
    let latest =
        crate::chat::latest_for_rooms(&state.node_db, &listed).await.map_err(AppError::Internal)?;
    let (seen_rows, _) = data.private_registers(ROOMS_SEEN).all().await?;
    let seen: std::collections::HashMap<String, i64> = seen_rows
        .into_iter()
        .filter_map(|r| r.value.trim().parse::<i64>().ok().map(|ms| (r.key, ms)))
        .collect();
    let (pin_rows, _) = data.private_registers(ROOMS_PINNED).all().await?;
    let pinned: std::collections::HashSet<String> =
        pin_rows.into_iter().filter(|r| r.value.trim() == "1").map(|r| r.key).collect();
    for item in items.iter_mut() {
        item.latest_ms = latest.get(&(item.author.clone(), item.doc_id.clone())).copied();
        item.seen_ms = seen.get(&format!("{}:{}", item.author, item.doc_id)).copied();
        item.pinned = pinned.contains(&format!("{}:{}", item.author, item.doc_id));
        // A left room is never bold (Curtis, 2026-09-19): nothing in it is this persona's
        // to catch up on until they rejoin.
        item.unread = !item.left
            && match (item.latest_ms, item.seen_ms) {
                (Some(l), Some(s)) => l > s,
                (Some(_), None) => true,
                (None, _) => false,
            };
    }
    // Active rooms first, left rooms beneath them, closed rooms at the very bottom for
    // everyone (Curtis, 2026-09-19) - each group by the newest word.
    items.sort_by(|a, b| {
        let stamp = |i: &RoomItem| i.latest_ms.unwrap_or(i.published_ms);
        a.closed
            .cmp(&b.closed)
            .then_with(|| a.left.cmp(&b.left))
            .then_with(|| stamp(b).cmp(&stamp(a)))
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    Ok(Json(serde_json::json!({ "items": items })))
}

/// GET `/api/identity/{root}/rooms/{author}/{doc}` - the room's door (CHAT.md, ruling 2):
/// who may be in the room is who may open the post. An open room admits anyone; a sealed
/// room admits whoever its seal admits, judged by the one gate with the room post as the
/// key document. Entering notes the room as joined by link, so it lists from now on.
async fn room_enter_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    let Some((h, _)) = crate::chat::room_head(&state, &author, &doc_id).await else {
        return Err(AppError::NotFound(crate::msg!(
            "chat.no-such-room-is-held-here",
            "can't find that room"
        )));
    };
    let group = crate::chat::room_group(&state, &author, &doc_id).await;
    let key = format!("{author}:{doc}");
    let (joined, left) = rooms_by_standing(&data).await?;
    let is_left = left.iter().any(|(a, d)| *a == author && *d == doc);
    // A group's room is a member's from the start, as it lists (`rooms_handler`).
    let already = group.is_some() || joined.iter().any(|(a, d)| *a == author && *d == doc);
    // A chat a stranger opened is a REQUEST until it is accepted (Curtis, 2026-09-20):
    // looking at it is not accepting it, so it neither joins nor goes on the sync beat.
    // The words are pulled once, here, because a request nobody can read is one nobody can
    // answer; what it does not get is a standing obligation on this computer.
    let other = crate::chat::im_other(&state, &root, &author, &doc_id).await;
    let request = match (&other, already, author == root) {
        (Some(other), false, false) => !placed(&data, other).await?,
        _ => false,
    };
    if !already && !is_left && author != root && !request {
        data.private_registers(ROOMS_JOINED)
            .set(&key, &serde_json::json!({ "joined_ms": crate::clock::now_ms() }).to_string())
            .await?;
    }
    if request {
        if let Err(e) = crate::chat::sync_room(&state, &root, &author, &doc_id).await {
            tracing::debug!(error = ?e, "a chat request's words did not arrive");
        }
    }
    // The node keeps an opened room pulled for a while (CHAT.md, slice 2) - unless this
    // persona left it (Curtis, 2026-09-19): a look at a left room is a look, not a rejoin,
    // and the room stays unsynced until the rejoin door is asked.
    if !is_left && !request {
        crate::chat::open_room(&state.node_db, &root, &author, &doc)
            .await
            .map_err(AppError::Internal)?;
    }
    Ok(Json(serde_json::json!({
        "author": author,
        "doc_id": doc,
        "title": h.title,
        "trusted_only": if h.trusted_only { Some(true) } else { None },
        "onward": if h.onward { Some(true) } else { None },
        "published_ms": h.genesis_ms.unwrap_or(0),
        "mine": author == root,
        "joined": author != root && !is_left && !request,
        // A chat a stranger opened, not yet accepted (Curtis, 2026-09-20): the window says
        // who wants to talk and offers the two answers instead of a composer.
        "request": if request { Some(true) } else { None },
        "left": is_left,
        // Closed (ruling 10): the settled wish on the post.
        "closed": h.settled,
        // The creator's mutes (ruling 8), so the roster can sit them at the bottom and the
        // creator's own page can offer the button.
        "muted": crate::chat::muted_in(&state, &root, &author, &doc).await.into_iter().collect::<Vec<_>>(),
        // ...and the deputies (ruling 8), so the roster marks them and the right people see
        // the mute button.
        "deputies": crate::chat::deputies_in(&state, &root, &author, &doc).await.into_iter().collect::<Vec<_>>(),
        // The archive (CHAT.md, ruling 6): this node keeps the room whole, as its creator's
        // node or by its operator's full-sync.
        "archivist": crate::chat::archivist_here(&state, &author, &doc).await,
        "archived": crate::chat::archived(&state.node_db, &author, &doc).await.unwrap_or(false),
        // A private chat, and who it is with (ruling 12): the window wears the other
        // person's face and name, whichever of the two opened it.
        "im": if h.im { Some(true) } else { None },
        "other": other,
        // A group's room (plans/GROUP_ROOMS.md): its group, and whether this persona moderates
        // it - the creator, or an owner of the group.
        "group": group.map(hex::encode),
        "moderates": crate::chat::may_moderate(&state, &root, &author, &doc).await,
        // Its #general, which stays open (roster.rs `close_handler`).
        "standing": match &group {
            Some(g) => crate::roster::is_standing(&state, g, &author, &doc_id).await,
            None => false,
        },
        // ...and who can't be muted there: the group's owners.
        "owners": match &group {
            Some(g) => crate::roster::owners_of(&state, g).await,
            None => Vec::new(),
        },
    })))
}

/// POST / DELETE `/api/identity/{root}/rooms/{author}/{doc}/archive` - the full-sync button
/// (CHAT.md, ruling 6): the node's operator makes this node hold a room whole from now on,
/// pulling its whole history from the creator's node; DELETE lets the budget apply again.
async fn room_archive_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _data = store::open(&state, &session.account.id, &root).await?;
    // The operator's, from a signed-in browser, never an API key's (POLISH_AUDIT, 2026-12-19).
    crate::auth::refuse_key(&session)?;
    if !crate::auth::has_tag(&state.node_db, &session.account.id, crate::auth::TAG_NODE_ADMIN)
        .await?
    {
        return Err(AppError::Forbidden(crate::msg!(
            "identity.routes.only-the-nodes-operator-archives",
            "only this computer's owner can do that"
        )));
    }
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    crate::chat::set_archived(&state.node_db, &author, &doc, true)
        .await
        .map_err(AppError::Internal)?;
    let pulled = crate::chat::archive_pull(&state, &root, &author, &doc_id)
        .await
        .map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "archived": true, "pulled": pulled })))
}

async fn room_unarchive_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _data = store::open(&state, &session.account.id, &root).await?;
    // The operator's, from a signed-in browser, never an API key's (POLISH_AUDIT, 2026-12-19).
    crate::auth::refuse_key(&session)?;
    if !crate::auth::has_tag(&state.node_db, &session.account.id, crate::auth::TAG_NODE_ADMIN)
        .await?
    {
        return Err(AppError::Forbidden(crate::msg!(
            "identity.routes.only-the-nodes-operator-archives",
            "only this computer's owner can do that"
        )));
    }
    crate::chat::set_archived(&state.node_db, &author, &doc, false)
        .await
        .map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "archived": false })))
}

/// DELETE `/api/identity/{root}/rooms/{author}/{doc}` - leave (CHAT.md, ruling 9): local,
/// first-class, and only the link-joined note to forget here; a room a followed author
/// posted stays in the list as long as the follow does, since the list is the feed's.
async fn room_leave_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let key = format!("{author}:{doc}");
    // Left, not forgotten (Curtis, 2026-09-19): the register keeps the room with a left
    // stamp, so it lists beneath the active rooms and can be rejoined.
    // A group's room is a member's without joining it (`rooms_handler`), so leaving one is said
    // whether or not it was ever joined.
    let group_room = match hex_fixed::<16>(&doc, "doc id") {
        Ok(doc_id) => crate::chat::room_group(&state, &author, &doc_id).await.is_some(),
        Err(_) => false,
    };
    if group_room || joined_rooms(&data).await?.iter().any(|(a, d)| *a == author && *d == doc) {
        data.private_registers(ROOMS_JOINED)
            .set(&key, &serde_json::json!({ "left_ms": crate::clock::now_ms() }).to_string())
            .await?;
    }
    crate::chat::close_room(&state.node_db, &root, &author, &doc)
        .await
        .map_err(AppError::Internal)?;
    if let Ok(doc_id) = hex_fixed::<16>(&doc, "doc id") {
        crate::chat::leave_live(&state, &root, &author, &doc_id).await;
    }
    Ok(Json(serde_json::json!({ "left": true })))
}

/// POST / DELETE `/api/identity/{root}/rooms/{author}/{doc}/mutes/{who}` - the room's
/// moderation (CHAT.md, ruling 8; Curtis, 2026-09-20). The creator's own act, and only
/// theirs: a `mute` label on the room post naming the persona - which travels with the post,
/// seals with it, and every honest surface honours - and a line said in the room saying so,
/// because a moderation act in a shared room is not a secret.
async fn room_mute_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc, who)): Path<(String, String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    set_mute(session, state, root, author, doc, who, true).await
}

async fn room_unmute_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc, who)): Path<(String, String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    set_mute(session, state, root, author, doc, who, false).await
}

async fn set_mute(
    session: Session,
    state: AppState,
    root: String,
    author: String,
    doc: String,
    who: String,
    on: bool,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    // Nobody moderates a private chat (CHAT.md, ruling 12): mute and the badge are powers
    // over somebody else's record, and between two people the honest answers are to stop
    // talking and to block - both of which are one person's own, and neither of which asks
    // this door.
    if crate::chat::is_im(&state, &author, &doc_id).await {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.nobody-moderates-a-private-chat",
            "there's no moderating a private chat, so block them instead"
        )));
    }
    // The creator, or one they deputized (CHAT.md, ruling 8).
    if !crate::chat::may_moderate(&state, &root, &author, &doc).await {
        return Err(AppError::Forbidden(crate::msg!(
            "identity.routes.only-the-rooms-creator-moderates",
            "only the room's creator moderates it"
        )));
    }
    let subject = hex_fixed::<32>(&who, "persona root")?;
    // Compared, and kept, as the one spelling every other root has (POLISH_AUDIT, 2026-12-19):
    // uppercase hex walked past the guards below, and wrote a mute nothing reads.
    let who = hex::encode(subject);
    if who == root {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.you-cant-mute-yourself",
            "you can't mute yourself"
        )));
    }
    // A group's room (plans/GROUP_ROOMS.md): its owners moderate it, and none of them can be
    // muted in it, nor the room's creator.
    if let Some(group) = crate::chat::room_group(&state, &author, &doc_id).await {
        if crate::roster::is_owner(&state, &group, &who).await {
            return Err(AppError::Forbidden(crate::msg!(
                "identity.routes.an-owner-cant-be-muted",
                "one of the group's owners can't be muted in its rooms"
            )));
        }
        if who == author {
            return Err(AppError::Forbidden(crate::msg!(
                "identity.routes.the-creator-cant-be-muted",
                "the room's creator can't be muted in their own room"
            )));
        }
    }
    // A deputy's badge does not reach the creator, nor another deputy: the creator hands it
    // out and the creator takes it back, and a mute war between deputies is not moderation.
    if root != author {
        if who == author {
            return Err(AppError::Forbidden(crate::msg!(
                "identity.routes.a-deputy-cant-mute-the-creator",
                "a deputy can't mute the room's creator"
            )));
        }
        if crate::chat::deputies_in(&state, &root, &author, &doc).await.contains(&who) {
            return Err(AppError::Forbidden(crate::msg!(
                "identity.routes.a-deputy-cant-mute-a-deputy",
                "a deputy can't mute another deputy, so ask the room's creator"
            )));
        }
    }
    // And the room hears it (Curtis, 2026-09-20): a moderation act in a shared room is not
    // a block, which is the one refusal that stays unspoken.
    say_label(
        &state,
        &data,
        &root,
        &author,
        &doc,
        &doc_id,
        crate::chat::MUTE_KEY,
        &who,
        subject,
        on,
        if on { "muted" } else { "unmuted" },
        if on {
            ringtome_proto::registry::ChatMessage::NOTICE_MUTED
        } else {
            ringtome_proto::registry::ChatMessage::NOTICE_UNMUTED
        },
    )
    .await?;
    Ok(Json(serde_json::json!({ "muted": on })))
}

/// GET `/api/identity/{root}/rooms/search?q=[&group=]` - the words this persona may read, wherever
/// they were said (Curtis, 2026-09-20): every conversation this computer holds, newest
/// first, each hit naming its room and its line so the floor can be opened there.
async fn room_search_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _data = store::open(&state, &session.account.id, &root).await?;
    let group = q.group.as_deref().map(crate::roster::group_of).transpose()?;
    let items = crate::chat::search(
        &state,
        &root,
        q.q.as_deref().unwrap_or(""),
        group.as_ref(),
        q.limit.unwrap_or(30),
    )
    .await?;
    Ok(Json(serde_json::json!({ "items": items })))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: Option<String>,
    /// Only this group's rooms (its page's search).
    group: Option<String>,
    limit: Option<usize>,
}

/// POST / DELETE `/api/identity/{root}/rooms/{author}/{doc}/deputies/{who}` - the badge
/// (CHAT.md, ruling 8's moderators list; Curtis, 2026-09-20): the creator's own act, naming
/// a persona whose mutes count as theirs. A deputy cannot pass it on - only the creator
/// deputizes - and the room hears it said, as it hears a mute.
async fn room_deputize_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc, who)): Path<(String, String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    set_deputy(session, state, root, author, doc, who, true).await
}

async fn room_undeputize_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc, who)): Path<(String, String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    set_deputy(session, state, root, author, doc, who, false).await
}

async fn set_deputy(
    session: Session,
    state: AppState,
    root: String,
    author: String,
    doc: String,
    who: String,
    on: bool,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    // Nobody moderates a private chat (CHAT.md, ruling 12): mute and the badge are powers
    // over somebody else's record, and between two people the honest answers are to stop
    // talking and to block - both of which are one person's own, and neither of which asks
    // this door.
    if crate::chat::is_im(&state, &author, &doc_id).await {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.nobody-moderates-a-private-chat",
            "there's no moderating a private chat, so block them instead"
        )));
    }
    // Nobody deputizes in a group's room (Curtis, 2026-10-16): its owners moderate it.
    if crate::chat::room_group(&state, &author, &doc_id).await.is_some() {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-groups-rooms-have-no-deputies",
            "a group's rooms are moderated by its owners and have no deputies"
        )));
    }
    if root != author {
        return Err(AppError::Forbidden(crate::msg!(
            "identity.routes.only-the-rooms-creator-deputizes",
            "only the room's creator deputizes"
        )));
    }
    let subject = hex_fixed::<32>(&who, "persona root")?;
    if who == root {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.you-are-the-creator",
            "you are the room's creator"
        )));
    }
    say_label(
        &state,
        &data,
        &root,
        &author,
        &doc,
        &doc_id,
        crate::chat::DEPUTY_KEY,
        &who,
        subject,
        on,
        if on { "deputized" } else { "undeputized" },
        if on {
            ringtome_proto::registry::ChatMessage::NOTICE_DEPUTIZED
        } else {
            ringtome_proto::registry::ChatMessage::NOTICE_UNDEPUTIZED
        },
    )
    .await?;
    Ok(Json(serde_json::json!({ "deputy": on })))
}

/// One moderation label, said on the room post and then in the room: the shape a mute and a
/// badge share. The label seals with the room when the room is sealed, as every label does.
#[allow(clippy::too_many_arguments)]
async fn say_label(
    state: &AppState,
    data: &store::Store,
    root: &str,
    author: &str,
    doc: &str,
    doc_id: &[u8; 16],
    key: &str,
    who: &str,
    subject: [u8; 32],
    on: bool,
    word: &str,
    notice: u64,
) -> Result<(), AppError> {
    let target_author = hex_fixed::<32>(author, "author root")?;
    // A group's room keeps its moderation on the group's lanes, as its post's labels are
    // (plans/GROUP_ROOMS.md): a public label would name the group's post in public.
    if let Some(group) = crate::chat::room_group(state, author, doc_id).await {
        crate::roster::say_room_label(state, data, root, &group, author, doc_id, key, who, on)
            .await?;
    } else {
        let (label_key, value) =
            match crate::idface::seal_key_for(state, author, doc_id, root).await? {
                Some((_, post_key)) => (
                    crate::annotations::SEALED_KEY.to_string(),
                    crate::annotations::seal_statement(&post_key, key, who)
                        .map_err(AppError::Internal)?,
                ),
                None => (key.to_string(), who.to_string()),
            };
        data.public_annotations().say(&target_author, doc_id, &label_key, &value, on).await?;
        crate::fold::fold_now(state, root).await;
    }
    // Plain English on purpose: this is the fallback a reader that does not know the notice
    // kind shows, and a reader that does says the act in its own words.
    let said = format!("{word} {}", crate::speakable::speakable(&subject));
    crate::chat::say(
        state,
        data,
        root,
        author,
        doc_id,
        &said,
        None,
        false,
        None,
        None,
        Some((notice, subject)),
        None,
    )
    .await?;
    let _ = doc;
    Ok(())
}

/// POST `/api/identity/{root}/rooms/{author}/{doc}/join` - the rejoin (Curtis, 2026-09-19):
/// a left room becomes active again, synced from now on; the room's door is asked as at
/// the first entering.
async fn room_join_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    room_admits(&state, &root, &author, &doc).await?;
    accept_room(&state, &data, &root, &author, &doc).await?;
    Ok(Json(serde_json::json!({ "joined": true })))
}

/// In from now on: the rejoin's write, and a chat request's acceptance (Curtis,
/// 2026-09-20) - the room is this persona's to keep, listed, synced and rung, which is
/// exactly what a request is not until somebody says yes.
async fn accept_room(
    state: &AppState,
    data: &store::Store,
    root: &str,
    author: &str,
    doc: &str,
) -> Result<(), AppError> {
    if author != root {
        data.private_registers(ROOMS_JOINED)
            .set(
                &format!("{author}:{doc}"),
                &serde_json::json!({ "joined_ms": crate::clock::now_ms() }).to_string(),
            )
            .await?;
    }
    crate::chat::open_room(&state.node_db, root, author, doc).await.map_err(AppError::Internal)?;
    Ok(())
}

/// GET `/api/identity/{root}/rooms/{author}/{doc}/live` - the room's live socket (CHAT.md,
/// ruling 5): joins the room's topic for this persona, then streams `message` frames (the
/// floor moved - re-read it) and `presence` frames (who is here, who is typing). The one
/// inbound frame is `{"typing": bool}`, which becomes a beacon; a beacon every ten seconds
/// says "still here" while the socket stands.
async fn room_live_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Result<Response, AppError> {
    let _data = store::open(&state, &session.account.id, &root).await?;
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    let live = crate::chat::join(&state, &root, &author, &doc_id).await.map_err(|e| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.the-room-could-not-go-live",
            "the room could not go live: {why}",
            why = e
        ))
    })?;
    Ok(ws.on_upgrade(move |socket| async move {
        if let Err(e) = serve_room_live(socket, state, root, doc_id, live).await {
            tracing::debug!(room = %doc, "room live socket ended: {e:#}");
        }
    }))
}

async fn serve_room_live(
    mut socket: axum::extract::ws::WebSocket,
    state: AppState,
    root: String,
    doc: [u8; 16],
    live: std::sync::Arc<crate::chat::RoomLive>,
) -> anyhow::Result<()> {
    use axum::extract::ws::Message;
    let mut events = live.subscribe();
    let presence_frame = |live: &crate::chat::RoomLive| {
        let (here, typing) = live.presence_now();
        serde_json::json!({ "type": "presence", "here": here, "typing": typing }).to_string()
    };
    crate::chat::beacon(&state, &doc, &root, Some(false)).await;
    let mut last_sent = presence_frame(&live);
    socket.send(Message::Text(last_sent.clone().into())).await?;
    let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(10));
    heartbeat.tick().await;
    // Presence expires on its own clock (typing after six seconds, here after thirty), and
    // nothing rings when it does: this tick re-reads it and speaks only when it changed.
    let mut expiry = tokio::time::interval(std::time::Duration::from_secs(2));
    expiry.tick().await;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(crate::chat::LiveEvent::Message) => {
                    socket.send(Message::Text(serde_json::json!({ "type": "message" }).to_string().into())).await?;
                }
                Ok(crate::chat::LiveEvent::Presence) => {
                    let frame = presence_frame(&live);
                    if frame != last_sent {
                        last_sent = frame.clone();
                        socket.send(Message::Text(frame.into())).await?;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    socket.send(Message::Text(serde_json::json!({ "type": "message" }).to_string().into())).await?;
                }
                Err(_) => break,
            },
            inbound = socket.recv() => match inbound {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(typing) = v.get("typing").and_then(|t| t.as_bool()) {
                            crate::chat::beacon(&state, &doc, &root, Some(typing)).await;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            _ = heartbeat.tick() => {
                crate::chat::beacon(&state, &doc, &root, None).await;
            }
            _ = expiry.tick() => {
                let frame = presence_frame(&live);
                if frame != last_sent {
                    last_sent = frame.clone();
                    socket.send(Message::Text(frame.into())).await?;
                }
            }
        }
    }
    Ok(())
}

/// The room's door, for the message doors: admitted or refused with the same words the
/// enter door uses.
/// The seal's question at a ROOM's door, asked honestly (Curtis, 2026-09-20, having opened a
/// chat the other side never heard about): away from the author's node the audience is
/// unknowable, so a local "no" may only mean "this computer has not asked yet" - and for a
/// chat sealed to one person who does not follow its author, nothing else ever asks. So the
/// door asks the key lane once. The author's node judges by the audience it holds and grants
/// or refuses, and holding the room's key IS admission: every word in the room is sealed
/// under it. A refusal is remembered by the lane, so a stranger knocking costs one ask.
async fn room_seal_admits(
    state: &AppState,
    root: &str,
    author: &str,
    doc: &str,
    doc_id: &[u8; 16],
    via: Option<&str>,
) -> bool {
    if crate::idface::seal_admits(state, author, doc, root, via).await {
        return true;
    }
    crate::idface::key_for(state, author, doc_id, root, via).await.is_some()
}

async fn room_admits(
    state: &AppState,
    root: &str,
    author: &str,
    doc: &str,
) -> Result<[u8; 16], AppError> {
    let doc_id = hex_fixed::<16>(doc, "doc id")?;
    hex_fixed::<32>(author, "author root")?;
    let Some((h, _)) = crate::chat::room_head(state, author, &doc_id).await else {
        return Err(AppError::NotFound(crate::msg!(
            "chat.no-such-room-is-held-here",
            "can't find that room"
        )));
    };
    if h.format != Some(ringtome_proto::registry::doc_format::ROOM) {
        return Err(AppError::BadRequest(crate::msg!(
            "chat.that-post-is-not-a-room",
            "that post is not a room"
        )));
    }
    // The onward hop (Contact tags, ruling 7): a room reached through somebody's share is
    // admitted on their trust, one hop, exactly as the body door admits a shared post. The
    // sharer is the feed journal's byline - a room has no card to carry a `via`.
    // A group's room admits the group's members now (plans/GROUP_ROOMS.md; Curtis, 2026-10-16:
    // a removed member shouldn't be "seeing a room's output").
    if let Some(group) = crate::chat::room_group(state, author, &doc_id).await {
        if !crate::roster::is_member(state, &group, root).await {
            return Err(AppError::Forbidden(crate::msg!(
                "identity.routes.this-room-is-the-groups",
                "this room is the group's, and only its members can be in it"
            )));
        }
        return Ok(doc_id);
    }
    let via = crate::fanout::introducer(&state.node_db, root, author, doc).await;
    if h.trusted_only
        && author != root
        && !room_seal_admits(state, root, author, doc, &doc_id, via.as_deref()).await
    {
        return Err(AppError::Forbidden(crate::msg!(
            "identity.routes.this-room-is-sealed",
            "this room is sealed, and its author shares it only with people they trust"
        )));
    }
    Ok(doc_id)
}

#[derive(Deserialize)]
struct SayRequest {
    words: String,
    /// The line this answers with an emoji (CHAT.md, slice 9): its hash, hex.
    reacts_to: Option<String>,
    /// Take the emoji back instead of saying it (slice 9).
    retract: Option<bool>,
    /// The line of one's own these words replace (slice 8): its hash, hex.
    edits: Option<String>,
    /// The line of one's own to delete (slice 8): its hash, hex; the words are ignored.
    deletes: Option<String>,
}

#[derive(Deserialize)]
struct HistoryQuery {
    before_ms: Option<i64>,
    limit: Option<i64>,
    /// One line's address (Curtis, 2026-09-20): the page it sits on, rather than the newest.
    /// A line this computer does not hold falls back to the newest page, and the floor says so.
    at: Option<String>,
}

/// POST `/api/identity/{root}/rooms/{author}/{doc}/messages` - say one thing (CHAT.md,
/// ruling 3): an entry on this persona's own chain, on the room's lane.
async fn room_say_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
    Json(req): Json<SayRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    // Answering a chat request accepts it (Curtis, 2026-09-20): talking to somebody IS
    // agreeing to talk to them, so the button and the first word mean the same thing, and
    // there is no way to say something into a chat this computer then refuses to keep.
    if chat_request(&state, &data, &root, &author, &doc).await? {
        accept_room(&state, &data, &root, &author, &doc).await?;
    }
    let reacts_to = match req.reacts_to.as_deref() {
        Some(h) => Some(hex_fixed::<32>(h, "message hash")?),
        None => None,
    };
    let edits = match req.edits.as_deref() {
        Some(h) => Some(hex_fixed::<32>(h, "message hash")?),
        None => None,
    };
    let deletes = match req.deletes.as_deref() {
        Some(h) => Some(hex_fixed::<32>(h, "message hash")?),
        None => None,
    };
    let (seq, said_ms) = crate::chat::say(
        &state,
        &data,
        &root,
        &author,
        &doc_id,
        &req.words,
        reacts_to,
        req.retract.unwrap_or(false),
        edits,
        deletes,
        None,
        // What the line is made with (made_with.rs): an agent's, a key's, or a person's.
        session.made_with(),
    )
    .await?;
    Ok(Json(serde_json::json!({ "seq": seq, "said_ms": said_ms })))
}

/// GET `/api/identity/{root}/rooms/{author}/{doc}/messages` - the room's recent history as
/// this node holds it, newest first; `?before_ms=` pages back.
async fn room_history_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
    axum::extract::Query(q): axum::extract::Query<HistoryQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _data = store::open(&state, &session.account.id, &root).await?;
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    // A line's address names where to land; the door turns it into the moment, and the
    // history reads around it (Curtis, 2026-09-20).
    let at_ms = match q.at.as_deref() {
        Some(hash) => {
            let hash = hex_fixed::<32>(hash, "message hash")?;
            crate::chat::said_at(&state, &author, &doc, &hash).await
        }
        None => None,
    };
    let before_ms = at_ms.map(|ms| ms + 1).or(q.before_ms);
    let (items, closed, more, total) = crate::chat::history(
        &state,
        &root,
        &author,
        &doc_id,
        before_ms,
        q.limit.unwrap_or(crate::chat::HISTORY_PAGE),
        at_ms,
    )
    .await?;
    // The feed's room card reads this door too, and needs to know what kind of room it is
    // drawing (Curtis, 2026-09-20): in a chat for two the creator is the other person, and
    // their picture wears the veil like anybody else's.
    Ok(Json(serde_json::json!({
        "items": items,
        "closed": closed,
        "more": more,
        "total": total,
        "im": if crate::chat::is_im(&state, &author, &doc_id).await { Some(true) } else { None },
    })))
}

/// GET `/api/identity/{root}/rooms/{author}/{doc}/chatters` - who has visibly spoken here,
/// newest speaker first, with when (Curtis, 2026-09-18: the room's only roster).
async fn room_chatters_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _data = store::open(&state, &session.account.id, &root).await?;
    room_admits(&state, &root, &author, &doc).await?;
    let mut rows =
        crate::chat::chatters(&state.node_db, &author, &doc).await.map_err(AppError::Internal)?;
    // Muted last (Curtis, 2026-09-20), still named: moderation is a public act, and the
    // creator unmutes from this list.
    let muted = crate::chat::muted_in(&state, &root, &author, &doc).await;
    let deputies = crate::chat::deputies_in(&state, &root, &author, &doc).await;
    rows.sort_by(|a, b| {
        muted.contains(&a.0).cmp(&muted.contains(&b.0)).then_with(|| b.1.cmp(&a.1))
    });
    let roots: Vec<String> = rows.iter().map(|(r, _)| r.clone()).collect();
    let bylines =
        crate::profiles::bylines(&state.node_db, &roots).await.map_err(AppError::Internal)?;
    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(root, last_ms)| {
            let b = bylines.get(&root);
            serde_json::json!({
                "muted": muted.contains(&root),
                "deputy": deputies.contains(&root),
                "root": root,
                "last_ms": last_ms,
                "name": b.and_then(|b| b.name.clone()),
                "avatar": b.and_then(|b| b.avatar.clone()),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "items": items })))
}

/// POST `/api/identity/{root}/rooms/{author}/{doc}/sync` - pull the room now: the directory
/// from the creator's node, then each speaker's chain (CHAT.md, ruling 4).
async fn room_sync_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _data = store::open(&state, &session.account.id, &root).await?;
    let doc_id = room_admits(&state, &root, &author, &doc).await?;
    let n = crate::chat::sync_room(&state, &root, &author, &doc_id)
        .await
        .map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "exchanged": n })))
}

/// GET `/api/identity/{root}/feed/labels` - the facets (2026-09-07): every bucket and every
/// tag across the reader's WHOLE journal with how often each appears, buckets first, the
/// author's own statements only, over exactly the rows the reader may see. Given the feed's
/// own narrowing (`bucket=`, `tag=`, `kind=`, `q=` - Curtis, 2026-09-27), counted over what
/// the narrowed feed shows, each row per `search::facet_sets`.
async fn feed_labels_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    axum::extract::Query(q): axum::extract::Query<LabelsQuery>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<Json<serde_json::Value>, AppError> {
    feed_labels_answer(session, state, root, q, raw, crate::fanout::FEED_FORMATS, None).await
}

/// GET `/api/identity/{root}/rss/feed/labels` - the filter strip of Horse's RSS's merged view.
async fn rss_feed_labels_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    axum::extract::Query(q): axum::extract::Query<LabelsQuery>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<Json<serde_json::Value>, AppError> {
    feed_labels_answer(session, state, root, q, raw, RSS_FORMATS, None).await
}

/// GET `/api/identity/{root}/rss/{feed}/feed/labels` - one followed feed's filter strip.
async fn rss_one_feed_labels_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, feed)): Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<LabelsQuery>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<Json<serde_json::Value>, AppError> {
    let only = format!("{}{feed}", crate::feedreader::AUTHOR);
    feed_labels_answer(session, state, root, q, raw, RSS_FORMATS, Some(only)).await
}

async fn feed_labels_answer(
    session: Session,
    state: AppState,
    root: String,
    q: LabelsQuery,
    raw: Option<String>,
    formats: &'static [&'static str],
    only: Option<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let only = only.as_deref();
    let owned = store::open(&state, &session.account.id, &root).await?;
    // Kept an hour, unless something moved first (search.rs's cloud cache): the whole request is
    // the key, so every dial stop, window and pick is its own cloud.
    let key = format!(
        "{root}{}{}?{}",
        formats.join(","),
        only.unwrap_or(""),
        raw.as_deref().unwrap_or("")
    );
    let stamp = crate::search::cloud_stamp(&state, &root);
    if let Some(cloud) = crate::search::cached_cloud(&key, stamp) {
        return Ok(Json(cloud));
    }
    // A year of the feed, or a shorter best window (2026-09-28, PROJECT_PLAN's Scores and sort
    // orders, *Shape*): counted over that - honestly bounded, where the newest 5000 rows were a
    // bound nobody could see. The reader's own posts only when the feed shows them ("me"), and
    // only what the dial's stop shows - in SQL, off the time index.
    let since = crate::clock::now_ms() - crate::score::window_ms(q.window.as_deref());
    let facts: crate::selectivity::Facts = owned.contacts().await?.into_iter().collect();
    let stop = q.stop.as_deref().filter(|s| !s.is_empty() && *s != "explorer");
    let levels = match stop {
        Some(_) => crate::speculative::levels_for(&state.node_db, &root)
            .await
            .map_err(AppError::Internal)?,
        None => Default::default(),
    };
    let filter = crate::fanout::JournalFilter {
        own: wants_own(&q.me),
        formats,
        author: only,
        since_ms: Some(since),
        stop: stop.and_then(|s| crate::selectivity::stop_rule(s, &facts, &levels)),
        ..crate::fanout::JournalFilter::feed(&root)
    };
    let mut rows =
        crate::fanout::journal_all(&state.node_db, &filter).await.map_err(AppError::Internal)?;
    // Searching inside the cloud: the words' posts off the inverted index, when they are few
    // enough to name, meet the year here - and the words are then settled, not asked again of
    // every post's bag. Commoner words fall to the per-post judgment below.
    let mut narrow = crate::search::Narrow::parse(raw.as_deref(), q.q.as_deref());
    if !narrow.terms.is_empty() {
        crate::search::index_head(&state, &root).await.map_err(AppError::Internal)?;
    }
    if let Some(found) =
        crate::search::posts_with_terms(&state.node_db, &narrow.terms, &narrow.pairs, 5000)
            .await
            .map_err(AppError::Internal)?
    {
        rows.retain(|r| found.contains(&(r.author_root.clone(), r.doc_id.clone())));
        narrow.terms.clear();
        narrow.pairs.clear();
    }
    // The groups row (Curtis, 2026-10-16): each group's posts in the window, counted before the
    // group picks narrow the rows - a group row lists the groups to pick from - and then the
    // picks narrow every other row's counts to the groups picked, as any pick does.
    let mut per_group: std::collections::BTreeMap<String, i64> = Default::default();
    for r in &rows {
        if let Some(g) = &r.group {
            *per_group.entry(g.id.clone()).or_default() += 1;
        }
    }
    rows.retain(|r| match &r.group {
        Some(g) => {
            (narrow.groups.is_empty() || narrow.groups.contains(&g.id))
                && !narrow.not_groups.contains(&g.id)
        }
        None => narrow.groups.is_empty(),
    });
    let rows = readable_feed_rows(&state, &root, rows).await;
    let kinds = feed_kinds(&state, &rows).await?;
    let candidates: Vec<crate::search::Candidate> = rows
        .iter()
        .zip(kinds.iter())
        .map(|(r, kind)| crate::search::Candidate {
            author_root: r.author_root.clone(),
            doc_hex: r.doc_id.clone(),
            title: r.title.clone(),
            updated_ms: r.updated_ms,
            kind,
        })
        .collect();
    // Every label on the window's posts, as this reader may see them, in one read.
    let known = crate::annotations::for_journal_since(&state, &root, since)
        .await
        .map_err(AppError::Internal)?;
    let unpicked = crate::search::Narrow {
        terms: narrow.terms.clone(),
        pairs: narrow.pairs.clone(),
        ..Default::default()
    };
    let whole = crate::search::facets_json_with(
        &state,
        &candidates,
        &unpicked,
        Some(&root),
        0,
        Some(&known),
    )
    .await
    .map_err(AppError::Internal)?;
    // A pick past THINNING_CAP posts leaves the lists unthinned (Curtis: a positive emoji picked
    // could be a bastard of an expensive time) - the pick's size read off the whole counts
    // before any work: a tag's count, the smallest among tags picked together, the sum among
    // either-of buckets or kinds. The posts themselves still narrow.
    let picked_size = picked_size(&whole, &narrow);
    let mut facets = if picked_size.is_some_and(|n| n > THINNING_CAP) || !narrow.picks_any() {
        whole
    } else {
        crate::search::facets_json_with(&state, &candidates, &narrow, Some(&root), 0, Some(&known))
            .await
            .map_err(AppError::Internal)?
    };
    let ids: std::collections::BTreeSet<String> = per_group.keys().cloned().collect();
    let names = crate::roster::group_names(&state, &ids).await.map_err(AppError::Internal)?;
    facets["groups"] = serde_json::Value::Array(
        per_group
            .into_iter()
            .map(|(id, count)| {
                serde_json::json!({ "value": id, "count": count, "name": names.get(&id) })
            })
            .collect(),
    );
    crate::search::keep_cloud(key, stamp, facets.clone());
    Ok(Json(facets))
}

/// Past this many posts, a pick leaves the tag cloud's lists unthinned (Curtis, 2026-09-27).
const THINNING_CAP: i64 = 1000;

/// How many posts the picks narrow to at most, read off the unpicked counts: within a row the sum
/// of its "only" picks (any of them, 2026-10-01) - a tag family is a row - across the rows, the
/// smallest of those. A chip
/// left out only takes away, so it bounds nothing. `None` when nothing is picked "only".
fn picked_size(whole: &serde_json::Value, narrow: &crate::search::Narrow) -> Option<i64> {
    let count = |row: &str, value: &str| -> i64 {
        whole[row]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["value"] == value))
            .and_then(|i| i["count"].as_i64())
            .unwrap_or(0)
    };
    let mut sizes: Vec<i64> = Vec::new();
    // Each tag family is a row of its own (search::tag_family).
    for family in 0..3 {
        let picked: Vec<&String> =
            narrow.tags.iter().filter(|t| crate::search::tag_family(t) == family).collect();
        if !picked.is_empty() {
            sizes.push(picked.iter().map(|t| count("tags", t)).sum());
        }
    }
    if !narrow.buckets.is_empty() {
        sizes.push(narrow.buckets.iter().map(|b| count("buckets", b)).sum());
    }
    if !narrow.kinds.is_empty() {
        sizes.push(narrow.kinds.iter().map(|k| count("kinds", k)).sum());
    }
    if !narrow.authors.is_empty() {
        sizes.push(narrow.authors.iter().map(|a| count("authors", a)).sum());
    }
    sizes.into_iter().min()
}

/// GET `/api/identity/{root}/feed` - one page of the reader's arrival journal, strictly
/// chronological, dressed with everything a row needs to render: byline from the cache (never
/// a database per face) and `mine` for the reader's own posts (which appear like anyone
/// else's - they follow themselves by hosting).
///
/// What is deliberately NOT here: ranking. How a good feed orders is a research problem this
/// draft does not attempt; the interest dials shape RENDERING only, client-side, off the
/// reader's own mirror.
///
/// Also deliberately not here, as of 2026-08-09: **read state**. A feed has no unread count,
/// no dot, and no "only what's new" - see PROJECT_PLAN, One Cursor. The bell keeps its
/// watermark; a chronological river does not get a chore attached.
async fn feed_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    axum::extract::Query(q): axum::extract::Query<FeedQuery>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<Json<serde_json::Value>, AppError> {
    feed_answer(session, state, root, q, raw, crate::fanout::FEED_FORMATS, None).await
}

/// GET `/api/identity/{root}/rss/feed` - the feed, narrowed to followed feeds' items: Horse's
/// RSS's merged view (plans/RSS.md, _Feed items are posts_), paged and filtered as the feed is.
async fn rss_feed_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    axum::extract::Query(q): axum::extract::Query<FeedQuery>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<Json<serde_json::Value>, AppError> {
    feed_answer(session, state, root, q, raw, RSS_FORMATS, None).await
}

/// GET `/api/identity/{root}/rss/{feed}/feed` - one followed feed's items, as the merged view.
async fn rss_one_feed_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, feed)): Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<FeedQuery>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<Json<serde_json::Value>, AppError> {
    let only = format!("{}{feed}", crate::feedreader::AUTHOR);
    feed_answer(session, state, root, q, raw, RSS_FORMATS, Some(only)).await
}

/// A followed feed's items alone (feedreader.rs).
const RSS_FORMATS: &[&str] = &["rss"];

/// The feed's answer, over journal rows of these formats.
async fn feed_answer(
    session: Session,
    state: AppState,
    root: String,
    q: FeedQuery,
    raw: Option<String>,
    formats: &'static [&'static str],
    only: Option<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let only = only.as_deref();
    // Ownership is the only reason to open the reader's own store here (the feed itself is a
    // node.db memo), and `store::open` is that check.
    let _owned = store::open(&state, &session.account.id, &root).await?;
    let before = match (q.before_ms, q.before_doc) {
        (Some(ms), Some(doc)) => Some((ms, doc)),
        _ => None,
    };
    let page = crate::idface::POSTS_PAGE;
    let narrow = crate::search::Narrow::parse(raw.as_deref(), q.q.as_deref());
    let mut after: Option<String> = None;
    // Hot's lifted posts (slice 2): scored two whole likes or more - the card's top emphasis.
    let mut lifted: std::collections::HashSet<(String, String)> = Default::default();
    let (mut rows, more) = if q.sort.as_deref() == Some("hot") {
        // Hot (PROJECT_PLAN's Scores and sort orders, slice 2): each post at its time plus an hour a
        // like, all of time, the dials brought up to date first as best's are.
        let facts: crate::selectivity::Facts = _owned.contacts().await?.into_iter().collect();
        crate::score::refresh_dials(&state, &root, &facts).await.map_err(AppError::Internal)?;
        let filter = crate::fanout::JournalFilter {
            formats,
            author: only,
            ..feed_filter(&state, &facts, &root, wants_own(&q.me), None, q.stop.as_deref()).await?
        };
        let mut ranked: Vec<(crate::score::HotRank, crate::fanout::FeedRow, i64)> = if narrow
            .is_empty()
        {
            let cursor = q.after.as_deref().and_then(crate::score::HotRank::parse);
            crate::fanout::hot_page(&state.node_db, &filter, cursor, page + 1)
                .await
                .map_err(AppError::Internal)?
        } else {
            // A search or the picks inside hot: narrowed off the indexes, ordered by hot key.
            let all = narrowed(&state, &root, &filter, &narrow).await?;
            let pairs: Vec<(String, String)> =
                all.iter().map(|r| (r.author_root.clone(), r.doc_id.clone())).collect();
            let scores = crate::score::stored_for(&state.node_db, &root, &pairs)
                .await
                .map_err(AppError::Internal)?;
            let mut ranked: Vec<_> = all
                .into_iter()
                .map(|r| {
                    let milli = scores
                        .get(&(r.author_root.clone(), r.doc_id.clone()))
                        .copied()
                        .unwrap_or(0);
                    (
                        crate::score::HotRank {
                            hot_ms: crate::score::hot_of(r.published_ms, milli),
                            doc_id: r.doc_id.clone(),
                        },
                        r,
                        milli,
                    )
                })
                .collect();
            ranked
                .sort_by(|(a, _, _), (b, _, _)| (b.hot_ms, &b.doc_id).cmp(&(a.hot_ms, &a.doc_id)));
            ranked
        };
        let more = narrow.is_empty() && ranked.len() as i64 > page;
        if narrow.is_empty() {
            ranked.truncate(page as usize);
            if more {
                after = ranked.last().map(|(r, _, _)| r.token());
            }
        }
        lifted = ranked
            .iter()
            .filter(|(_, _, milli)| *milli >= crate::score::LIFT_MILLI)
            .map(|(_, r, _)| (r.author_root.clone(), r.doc_id.clone()))
            .collect();
        (ranked.into_iter().map(|(_, r, _)| r).collect(), more)
    } else if q.sort.as_deref() == Some("best") {
        // Best (PROJECT_PLAN's Scores and sort orders, *Shape*): the stored scores brought up to
        // the reader's dials as they are now - a dial moved on any device, a block included, is
        // in this page - then read in score order, off the indexes.
        let facts: crate::selectivity::Facts = _owned.contacts().await?.into_iter().collect();
        crate::score::refresh_dials(&state, &root, &facts).await.map_err(AppError::Internal)?;
        let since = crate::clock::now_ms() - crate::score::window_ms(q.window.as_deref());
        let own = wants_own(&q.me);
        if narrow.is_empty() {
            let stop = q.stop.as_deref().filter(|s| !s.is_empty() && *s != "explorer");
            let levels = match stop {
                Some(_) => crate::speculative::levels_for(&state.node_db, &root)
                    .await
                    .map_err(AppError::Internal)?,
                None => Default::default(),
            };
            let filter = crate::fanout::JournalFilter {
                own,
                formats,
                author: only,
                since_ms: Some(since),
                stop: stop.and_then(|s| crate::selectivity::stop_rule(s, &facts, &levels)),
                ..crate::fanout::JournalFilter::feed(&root)
            };
            let cursor = q.after.as_deref().and_then(crate::score::Rank::parse);
            let mut ranked = crate::fanout::best_page(&state.node_db, &filter, cursor, page + 1)
                .await
                .map_err(AppError::Internal)?;
            let more = ranked.len() as i64 > page;
            ranked.truncate(page as usize);
            if more {
                after = ranked.last().map(|(r, _)| r.token());
            }
            (ranked.into_iter().map(|(_, r)| r).collect(), more)
        } else {
            // A search or the picks inside best: narrowed off the indexes, then ordered by the
            // stored scores.
            let filter = crate::fanout::JournalFilter {
                formats,
                author: only,
                ..feed_filter(&state, &facts, &root, own, Some(since), q.stop.as_deref()).await?
            };
            let all = narrowed(&state, &root, &filter, &narrow).await?;
            let pairs: Vec<(String, String)> =
                all.iter().map(|r| (r.author_root.clone(), r.doc_id.clone())).collect();
            let scores = crate::score::stored_for(&state.node_db, &root, &pairs)
                .await
                .map_err(AppError::Internal)?;
            let mut ranked: Vec<(crate::score::Rank, crate::fanout::FeedRow)> = all
                .into_iter()
                .map(|r| {
                    let milli = scores
                        .get(&(r.author_root.clone(), r.doc_id.clone()))
                        .copied()
                        .unwrap_or(0);
                    (
                        crate::score::Rank {
                            milli,
                            published_ms: r.published_ms,
                            doc_id: r.doc_id.clone(),
                        },
                        r,
                    )
                })
                .collect();
            ranked.sort_by(|(a, _), (b, _)| {
                if a.before(b) {
                    std::cmp::Ordering::Less
                } else if b.before(a) {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            });
            (ranked.into_iter().map(|(_, r)| r).collect(), false)
        }
    } else if narrow.is_empty() {
        let filter = crate::fanout::JournalFilter {
            own: wants_own(&q.me),
            formats,
            author: only,
            ..crate::fanout::JournalFilter::feed(&root)
        };
        let mut rows =
            crate::fanout::journal_page(&state.node_db, &filter, before.clone(), page + 1)
                .await
                .map_err(AppError::Internal)?;
        let more = rows.len() as i64 > page;
        rows.truncate(page as usize);
        (rows, more)
    } else {
        let facts: crate::selectivity::Facts = _owned.contacts().await?.into_iter().collect();
        let filter = crate::fanout::JournalFilter {
            formats,
            author: only,
            ..feed_filter(&state, &facts, &root, wants_own(&q.me), None, q.stop.as_deref()).await?
        };
        (narrowed(&state, &root, &filter, &narrow).await?, false)
    };

    // A sealed post this reader cannot open is not SHOWN at all (Curtis, 2026-09-02: "I'd
    // prefer it if the feed didn't show feed items I can't see") - a hollow card is just an
    // advertisement for a refusal. Checked live against the author's published trust, so
    // the row appears the moment the author trusts this reader; fails closed when the
    // author's chains are not mirrored here, exactly as the body gate would. The author-db
    // opens are bounded by the page's DISTINCT flagged authors - ordinarily zero.
    rows = readable_feed_rows(&state, &root, rows).await;
    let items = dress_feed(&state, &root, rows, &lifted).await?;
    let mut out = serde_json::json!({ "items": items, "more": more });
    if let Some(after) = after {
        out["after"] = serde_json::Value::String(after);
    }
    Ok(Json(out))
}

/// A page of feed rows dressed as the card renders them: bylines, sharers, replies, labels, the
/// reader's own audiences - each a read for the whole page, never one per row. `lifted` is hot's.
async fn dress_feed(
    state: &AppState,
    root: &str,
    rows: Vec<crate::fanout::FeedRow>,
    lifted: &std::collections::HashSet<(String, String)>,
) -> Result<Vec<FeedItem>, AppError> {
    // Who else passed each of these along - two indexed node.db reads for the whole page, never
    // per row (`fanout::followed_sharers` argues for deriving this rather than storing it).
    let sharers = crate::fanout::followed_sharers(&state.node_db, root, &rows)
        .await
        .map_err(AppError::Internal)?;

    // Which of the page's rows are replies, and each parent's journal dressing - two
    // page-scoped node.db reads, the sharers read's discipline (never per row).
    let reply_links = crate::replies::links_for(
        &state.node_db,
        &rows.iter().map(|r| (r.author_root.clone(), r.doc_id.clone())).collect::<Vec<_>>(),
    )
    .await
    .map_err(AppError::Internal)?;
    // Parents and roots alike get the journal's dressing, one read for both.
    let parents: Vec<(String, String)> =
        reply_links.values().flat_map(|l| [l.parent.clone(), l.root.clone()]).collect();
    let parent_cards = crate::fanout::journal_cards(&state.node_db, root, &parents)
        .await
        .map_err(AppError::Internal)?;
    let page_pairs: Vec<(String, String)> =
        rows.iter().map(|r| (r.author_root.clone(), r.doc_id.clone())).collect();
    // A group post's labels too: the one memo holds them, admitted for its members (ONE_FEED.md).
    let known_labels = crate::annotations::for_posts(state, &page_pairs, Some(root))
        .await
        .map_err(AppError::Internal)?;
    // Each group post's group by name: the journal keeps the id.
    let group_ids: std::collections::BTreeSet<String> =
        rows.iter().filter_map(|r| r.group.as_ref().map(|g| g.id.clone())).collect();
    let group_names =
        crate::roster::group_names(state, &group_ids).await.map_err(AppError::Internal)?;
    let group_drafts = if group_ids.is_empty() {
        Default::default()
    } else {
        crate::roster::drafts_of_posts(state, root).await.map_err(AppError::Internal)?
    };
    // The public groups counting these public posts as theirs.
    let as_groups = crate::roster::public_groups_of(
        state,
        &rows
            .iter()
            .filter(|r| r.group.is_none())
            .map(|r| (r.author_root.clone(), r.doc_id.clone()))
            .collect::<Vec<_>>(),
    )
    .await;
    let feed_cards =
        crate::feedreader::cards(&state.node_db, &page_pairs).await.map_err(AppError::Internal)?;
    let reply_counts = crate::replies::known_counts(
        &state.node_db,
        &rows.iter().map(|r| (r.author_root.clone(), r.doc_id.clone())).collect::<Vec<_>>(),
    )
    .await
    .map_err(AppError::Internal)?;

    // Bylines for authors AND sharers: "X shared Y's post" needs two names, and asking for
    // them in one lookup beats a second round of database opens at render time. The other
    // sharers ride the same lookup for the same reason - a hover list of twelve faces must not
    // become twelve queries.
    let mut authors: Vec<String> = rows.iter().map(|r| r.author_root.clone()).collect();
    authors.extend(reply_links.values().flat_map(|l| [l.parent.0.clone(), l.root.0.clone()]));
    authors.extend(known_labels.values().flatten().map(|a| a.annotator.clone()));
    authors.extend(rows.iter().filter_map(|r| r.via_root.clone()));
    authors.extend(rows.iter().filter_map(|r| r.suggested_via.clone()));
    authors.extend(sharers.values().flatten().cloned());
    let bylines =
        crate::profiles::bylines(&state.node_db, &authors).await.map_err(AppError::Internal)?;
    // The path bands, only when a page actually carries suggested rows - the common page
    // costs nothing new.
    let levels = if rows.iter().any(|r| r.suggested_via.is_some()) {
        crate::speculative::levels_for(&state.node_db, root).await.map_err(AppError::Internal)?
    } else {
        Default::default()
    };

    // Your own sealed posts name their list (Contact tags, ruling 4): fetched before the
    // dressing below, which is not async.
    let mut own_audiences: std::collections::HashMap<String, String> = Default::default();
    for r in rows.iter().filter(|r| r.trusted_only && r.author_root == root) {
        if let Ok(Some(tag)) =
            crate::postkeys::audience(&state.node_db, &r.author_root, &r.doc_id).await
        {
            own_audiences.insert(r.doc_id.clone(), tag);
        }
    }
    let items: Vec<FeedItem> = rows
        .into_iter()
        .map(|r| {
            let mine = r.author_root == root;
            let byline = bylines.get(&r.author_root).cloned().unwrap_or_default();

            // Who leads the line. `feed_shares` is earliest-first and is the LIVE list, so its
            // head is the introducer - and when that person has since withdrawn, the head becomes
            // whoever is earliest among those still sharing it. That distinction is the point:
            // `feed_journal.via_root` remembers who brought this row and never changes, which is
            // right for the row's history and wrong for a byline, because a byline is a claim in
            // the present tense and nobody should be credited with a recommendation they took back.
            //
            // The row's own memory is the fallback for the one case the live list cannot answer:
            // nobody the reader follows shares it any more, and yet the row is still here. That
            // state is arguably a row that should have been retired rather than re-bylined, and
            // deciding so is a question for the retraction rules rather than for this handler -
            // until then, how it reached you is the truest thing left to say about it.
            let crowd = sharers.get(&(r.author_root.clone(), r.doc_id.clone()));
            let lead = crowd.and_then(|list| list.first()).or(r.via_root.as_ref()).cloned();
            let via_byline = lead.as_ref().and_then(|v| bylines.get(v));
            let via_name = via_byline.and_then(|b| b.name.clone());
            let via_avatar = via_byline.and_then(|b| b.avatar.clone());
            // Everyone but the lead. The count is what is actually shown plus the lead, so the
            // number and the names can never disagree.
            let others: Vec<&String> =
                crowd.map(|list| list.iter().skip(1).collect()).unwrap_or_default();
            let via_count = match (&lead, others.len()) {
                (Some(_), n) if n > 0 => Some(n + 1),
                _ => None,
            };
            let via_others: Vec<Sharer> = others
                .into_iter()
                .take(crate::fanout::VIA_OTHERS_CAP)
                .map(|holder| {
                    let b = bylines.get(holder).cloned().unwrap_or_default();
                    Sharer { root: holder.clone(), name: b.name, avatar: b.avatar }
                })
                .collect();
            let suggested_via_name =
                r.suggested_via.as_ref().and_then(|v| bylines.get(v)).and_then(|b| b.name.clone());
            let suggested_level =
                r.suggested_via.as_ref().and_then(|_| levels.get(&r.author_root).cloned());
            let replies = reply_counts
                .get(&(r.author_root.clone(), r.doc_id.clone()))
                .copied()
                .filter(|n| *n > 0);
            let dress = |(pa, pd): &(String, String)| {
                let card = parent_cards.get(&(pa.clone(), pd.clone()));
                ReplyCard {
                    author: pa.clone(),
                    doc_id: pd.clone(),
                    name: bylines.get(pa).and_then(|b| b.name.clone()),
                    title: card.map(|(t, _)| t.clone()).filter(|t| !t.is_empty()),
                    published_ms: card.map(|(_, ms)| *ms),
                }
            };
            let annotations: Vec<AnnotationCard> = known_labels
                .get(&(r.author_root.clone(), r.doc_id.clone()))
                .map(|list| {
                    list.iter()
                        .map(|a| AnnotationCard {
                            annotator_name: bylines.get(&a.annotator).and_then(|b| b.name.clone()),
                            annotator: a.annotator.clone(),
                            key: a.key.clone(),
                            value: a.value.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let links = reply_links.get(&(r.author_root.clone(), r.doc_id.clone()));
            let reply_to = links.map(|l| dress(&l.parent));
            let thread_root = links.filter(|l| l.root != l.parent).map(|l| dress(&l.root));
            let audience = if mine { own_audiences.get(&r.doc_id).cloned() } else { None };
            let is_lifted = lifted.contains(&(r.author_root.clone(), r.doc_id.clone()));
            FeedItem {
                feed: feed_cards.get(&(r.author_root.clone(), r.doc_id.clone())).cloned(),
                group_draft: r
                    .group
                    .as_ref()
                    .filter(|_| mine)
                    .and_then(|g| group_drafts.get(&(g.id.clone(), r.doc_id.clone())).cloned()),
                as_group: as_groups
                    .get(&(r.author_root.clone(), r.doc_id.clone()))
                    .map(|(id, name)| AsGroupCard { id: id.clone(), name: name.clone() }),
                group: r.group.map(|g| GroupCard {
                    name: group_names.get(&g.id).cloned().unwrap_or(g.name),
                    pinned: match g.pin {
                        2 => Some("owner"),
                        1 => Some("member"),
                        _ => None,
                    },
                    id: g.id,
                    hidden: g.hidden,
                    owner: g.owns,
                }),
                lifted: is_lifted,
                mine,
                author_name: byline.name,
                author_avatar: byline.avatar,
                author: r.author_root,
                doc_id: r.doc_id,
                audience,
                title: r.title,
                format: r.format,
                published_ms: r.published_ms,
                updated_ms: r.updated_ms,
                arrived_ms: r.arrived_ms,
                settled: r.settled,
                trusted_only: r.trusted_only,
                onward: r.onward,
                dated_ms: r.dated_ms,
                minted_ms: (r.minted_ms != 0).then_some(r.minted_ms),
                via: lead,
                via_name,
                via_avatar,
                via_others,
                via_count,
                suggested_level,
                suggested_via: r.suggested_via,
                suggested_via_name,
                replies,
                reply_to,
                thread_root,
                annotations,
            }
        })
        .collect();
    Ok(items)
}

/// GET `/api/identity/{root}/groups/{group}/posts/{doc}` - one group post, dressed as the feed's
/// card dresses it, for the post's own page (Curtis, 2026-10-16: a group post is a feed item you
/// can click into). Read off the reader's journal row for it, so it is there exactly when the feed
/// would show it: not to a non-member, and not to a member it's hidden from.
async fn group_post_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, group, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _owned = store::open(&state, &session.account.id, &root).await?;
    let group = crate::roster::group_of(&group)?;
    let row = crate::fanout::group_post_row(&state.node_db, &root, &group, &doc)
        .await
        .map_err(AppError::Internal)?
        .ok_or_else(|| {
            AppError::NotFound(crate::msg!("roster.no-such-post", "no such post in this group"))
        })?;
    let mut items = dress_feed(&state, &root, vec![row], &Default::default()).await?;
    Ok(Json(serde_json::json!({ "item": items.pop() })))
}

/// The public group a public post is the group's in (plans/PUBLIC_GROUPS.md), as its card names it.
#[derive(Serialize)]
struct AsGroupCard {
    id: String,
    name: String,
}

/// A group post's group, as its card names it.
#[derive(Serialize)]
struct GroupCard {
    id: String,
    name: String,
    /// An owner hid it from the group: the card says so (only owners and its author see it).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hidden: bool,
    /// The reader owns the group, so the card offers hide and show.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    owner: bool,
    /// Pinned in the group (slice 4d): by an `owner`, shown first, or by a `member`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pinned: Option<&'static str>,
}

/// The journal filter a feed request asks for: the reader's own posts or not, a window or not, and
/// the dial's stop with the reader's dials in it.
pub(crate) async fn feed_filter<'a>(
    state: &AppState,
    facts: &crate::selectivity::Facts,
    root: &'a str,
    own: crate::fanout::Own,
    since_ms: Option<i64>,
    stop: Option<&str>,
) -> Result<crate::fanout::JournalFilter<'a>, AppError> {
    let stop = stop.filter(|s| !s.is_empty() && *s != "explorer");
    let levels = match stop {
        Some(_) => crate::speculative::levels_for(&state.node_db, root)
            .await
            .map_err(AppError::Internal)?,
        None => Default::default(),
    };
    Ok(crate::fanout::JournalFilter {
        own,
        since_ms,
        stop: stop.and_then(|s| crate::selectivity::stop_rule(s, facts, &levels)),
        ..crate::fanout::JournalFilter::feed(root)
    })
}

/// The feed rows a search or the facet picks leave, newest first, at most `search::RESULTS_CAP`
/// (2026-09-28, PROJECT_PLAN's Scores and sort orders, *Shape*: off indexes, where this took the
/// newest 5000 journal rows and filtered them). Two roads, chosen per request: a word or a label
/// that names at most `SET_CAP` posts (the inverted index, the labels' value index) starts from
/// that small set and meets the journal by key; when every one is commoner, the feed is walked
/// newest first through `filter` until the matches are found - soon, since they are common. Either
/// way the exact judgment is `search::matching`'s.
///
/// The reader's group posts are rows of the same journal (plans/ONE_FEED.md), judged by the same
/// chips; the groups row is said in SQL (`JournalFilter::groups`), so a group pick leaves only its
/// posts, a public post being in no group.
async fn narrowed(
    state: &AppState,
    root: &str,
    filter: &crate::fanout::JournalFilter<'_>,
    narrow: &crate::search::Narrow,
) -> Result<Vec<crate::fanout::FeedRow>, AppError> {
    // The groups row is the journal's own column (ONE_FEED.md, slice 3): said in SQL, where the
    // walk and the sets meet the rows, so a group pick is a filter like any.
    let filter = crate::fanout::JournalFilter {
        groups: &narrow.groups,
        not_groups: &narrow.not_groups,
        ..filter.clone()
    };
    narrowed_public(state, root, &filter, narrow).await
}

/// [`narrowed`]'s walk: the feed journal's rows, public and group alike.
async fn narrowed_public(
    state: &AppState,
    root: &str,
    filter: &crate::fanout::JournalFilter<'_>,
    narrow: &crate::search::Narrow,
) -> Result<Vec<crate::fanout::FeedRow>, AppError> {
    const SET_CAP: usize = 5000;
    let db = &state.node_db;
    if !narrow.terms.is_empty() {
        crate::search::index_head(state, root).await.map_err(AppError::Internal)?;
    }
    let mut sets: Vec<std::collections::HashSet<(String, String)>> = Vec::new();
    if let Some(found) = crate::search::posts_with_terms(db, &narrow.terms, &narrow.pairs, SET_CAP)
        .await
        .map_err(AppError::Internal)?
    {
        sets.push(found);
    }
    // Any of a row's "only" picks (2026-10-01, OR within every row): a set only if every one of
    // them is small. A chip left out narrows nothing here - the judgment drops what carries it.
    for (key, picks) in [("tag", &narrow.tags), ("bucket", &narrow.buckets)] {
        if picks.is_empty() {
            continue;
        }
        let mut any: Option<std::collections::HashSet<(String, String)>> = Some(Default::default());
        for value in picks {
            match crate::annotations::posts_labelled(db, key, value, SET_CAP, true)
                .await
                .map_err(AppError::Internal)?
            {
                Some(found) => {
                    if let Some(set) = any.as_mut() {
                        set.extend(found);
                    }
                }
                None => any = None,
            }
            // A followed feed's items wear tags the memo never holds (feedreader.rs).
            if let (Some(set), "tag") = (any.as_mut(), key) {
                set.extend(
                    crate::feedreader::tagged(db, root, value).await.map_err(AppError::Internal)?,
                );
            }
        }
        sets.extend(any);
    }
    sets.sort_by_key(|s| s.len());
    let mut out: Vec<crate::fanout::FeedRow> = Vec::new();
    if let Some((first, rest)) = sets.split_first() {
        let posts: Vec<(String, String)> =
            first.iter().filter(|p| rest.iter().all(|s| s.contains(*p))).cloned().collect();
        let mut rows = crate::fanout::journal_rows_for(db, filter, &posts)
            .await
            .map_err(AppError::Internal)?;
        rows.sort_by(|a, b| (b.published_ms, &b.doc_id).cmp(&(a.published_ms, &a.doc_id)));
        judge(state, root, rows, narrow, &mut out).await?;
    } else {
        let mut cursor: Option<(i64, String)> = None;
        loop {
            let page = crate::fanout::journal_page(db, filter, cursor.clone(), 500)
                .await
                .map_err(AppError::Internal)?;
            let full = page.len() == 500;
            cursor = page.last().map(|r| (r.published_ms, r.doc_id.clone()));
            judge(state, root, page, narrow, &mut out).await?;
            if !full || out.len() >= crate::search::RESULTS_CAP {
                break;
            }
        }
    }
    out.truncate(crate::search::RESULTS_CAP);
    Ok(out)
}

/// Judge these rows (newest first) by `search::matching` and keep the ones that match.
async fn judge(
    state: &AppState,
    root: &str,
    rows: Vec<crate::fanout::FeedRow>,
    narrow: &crate::search::Narrow,
    out: &mut Vec<crate::fanout::FeedRow>,
) -> Result<(), AppError> {
    let kinds = feed_kinds(state, &rows).await?;
    let candidates: Vec<crate::search::Candidate> = rows
        .iter()
        .zip(kinds.iter())
        .map(|(r, kind)| crate::search::Candidate {
            author_root: r.author_root.clone(),
            doc_hex: r.doc_id.clone(),
            title: r.title.clone(),
            updated_ms: r.updated_ms,
            kind,
        })
        .collect();
    let keep: std::collections::HashSet<usize> =
        crate::search::matching(state, &candidates, narrow, Some(root))
            .await
            .map_err(AppError::Internal)?
            .into_iter()
            .collect();
    out.extend(rows.into_iter().enumerate().filter(|(i, _)| keep.contains(i)).map(|(_, r)| r));
    Ok(())
}

/// One page of notifications, dressed like feed rows: byline from the cache, seen-state from
/// the reader's own private chain. The page is small by construction - the memo collapses per
/// (author, kind), so its size is the reader's social circle, not their history.
const NOTIFICATIONS_PAGE: u32 = 100;

#[derive(Serialize)]
pub(crate) struct NotificationItem {
    pub(crate) author: String,
    pub(crate) kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) trust: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) interest: Option<String>,
    /// The row's own words, for kinds that carry some - 'tagged': the label(s) themselves.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
    /// The group the row is about, hex - the group kinds' (notifications.rs `KIND_GROUP_*`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) group: Option<String>,
    /// The group's name, joined server-side beside the group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) group_name: Option<String>,
    /// The referenced post's title and date, joined server-side for the bell's mini-card
    /// (2026-08-26): the doc is the READER's own post, so their open store answers in one
    /// read - no client fan-out, and the bell renders instantly. Absent when the row names
    /// no doc, or the post has since left the public shelf (the card degrades to a bare
    /// link whose 404 is the honest answer).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) doc_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) doc_published_ms: Option<i64>,
    pub(crate) updated_ms: i64,
    /// Above or below the reader's seen-watermark - their private-chain fact, so read-on-the-
    /// phone is read-on-the-laptop.
    pub(crate) seen: bool,
    /// This one ARRIVED (an envelope from someone the reader does not sync) rather than being
    /// derived from chains the reader already pulls. The client renders a stranger from their
    /// root alone - see the byline note on the handler.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) stranger: bool,
    /// Which document, for kinds about one (a share). Empty for relationship kinds.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) doc_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) author_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) author_avatar: Option<String>,
    /// What a STRANGER says they are called - a claim off the envelope, never a fetched
    /// profile. Kept in its own field rather than folded into `author_name` precisely so the
    /// client cannot render it where a verified name goes: it is shown beside the identity
    /// derived from their root, never in place of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) claimed_name: Option<String>,
}

/// GET `/api/identity/{root}/notifications` - one list, two sources.
///
/// **Derived** rows come from the node's `notifications` memo: things people the reader
/// already syncs did, folded locally. **Delivered** rows come from the reader's own inbox
/// chains: envelopes handed to one of their nodes by someone they do *not* sync. The reader
/// should not have to care which path a fact took, so both render in one stream ordered by
/// time (PROJECT_PLAN, Arrival and Attention).
///
/// **Delivered rows get no byline, deliberately.** An unadmitted stranger renders as derived
/// identity only - identicon and speakable words computed from their root - because claimed
/// identity costs a sync and you pay it only for people you have answered. That is one rule
/// serving two purposes: it bounds fan-out, and it stops a stranger putting a chosen name and
/// picture in front of you. Answering the door (following them) converts them to the derived
/// path, and the byline arrives with the relationship - including for a notice that arrived
/// *before* you answered, which [`undelivered_twice`] is what makes true.
///
/// Seen-state is a single watermark register (`notifications_seen/watermark`, a PUT to the
/// existing private KV surface): rows newer than it are unseen, and "mark read" is one write
/// that travels to every device. Per-row seen granularity waits for a kind that needs it.
/// The watermark is the persona's, so the stamps it is held against are too: a derived row
/// is stamped when the PERSONA first heard of it, not this computer ([`persona_stamp`]).
/// GET `/api/identity/{root}/push` - the key a browser subscribes against (webpush.rs), and the
/// endpoints this persona is already pushed to, so a browser can tell whether it is one of them.
async fn push_key_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    crate::identity::load_signing_key(&state.node_db, &state.keystore, &session.account.id, &root)
        .await?;
    let endpoints =
        crate::webpush::endpoints(&state.node_db, &root).await.map_err(AppError::Internal)?;
    Ok(Json(
        serde_json::json!({ "public_key": state.webpush.public_key(), "endpoints": endpoints }),
    ))
}

/// POST `/api/identity/{root}/push` - this browser's push subscription, as
/// `PushSubscription.toJSON()` spells it: notify this persona here while no tab is open.
async fn push_subscribe_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(sub): Json<crate::webpush::Subscription>,
) -> Result<Json<serde_json::Value>, AppError> {
    crate::identity::load_signing_key(&state.node_db, &state.keystore, &session.account.id, &root)
        .await?;
    crate::webpush::subscribe(&state, &root, &sub).await.map_err(|e| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.not-a-push-subscription",
            "not a push subscription this node can use: {e}",
            e = e
        ))
    })?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// POST `/api/identity/{root}/push/test` - push a test notification to this persona's browsers
/// now, and say what each push service answered (webpush.rs's diagnostic).
async fn push_test_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    crate::identity::load_signing_key(&state.node_db, &state.keystore, &session.account.id, &root)
        .await?;
    let report = crate::webpush::push_test(&state, &root).await.map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "deliveries": report })))
}

#[derive(serde::Deserialize)]
struct PushForget {
    endpoint: String,
}

/// POST `/api/identity/{root}/push/forget` - stop notifying this browser.
async fn push_forget_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<PushForget>,
) -> Result<Json<serde_json::Value>, AppError> {
    crate::identity::load_signing_key(&state.node_db, &state.keystore, &session.account.id, &root)
        .await?;
    crate::webpush::unsubscribe(&state, &root, &req.endpoint).await.map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn notifications_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let (mut items, watermark) = notification_items(&state, &data, &root).await?;

    // The mini-card join: every row that names a doc names one of the READER's own posts,
    // and their store is already open - one shelf read per doc'd row, page-bounded. The
    // one exception is a mention (2026-09-06), whose doc is the AUTHOR's post: the client's
    // card asks the author's shelf for its title itself, the way a reply's parent does.
    for item in items.iter_mut().filter(|i| {
        !i.doc_id.is_empty()
            && i.kind != crate::notifications::KIND_MENTIONED
            && i.kind != crate::notifications::KIND_ROOM_MENTION
            && i.group.is_none()
    }) {
        let Some(doc_id) =
            hex::decode(&item.doc_id).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
        else {
            continue;
        };
        if let Some(p) = crate::record::documents::public_doc(data.db(), &doc_id).await? {
            item.doc_title = Some(p.title);
            item.doc_published_ms = Some(p.genesis_ms);
        }
    }
    // A room mention's room, by name (Curtis, 2026-09-19): the room post's public title off
    // whatever this node holds of its author; a sealed room's title travels with its words,
    // and the bell's link asks the body door for it instead.
    for item in items
        .iter_mut()
        .filter(|i| i.kind == crate::notifications::KIND_ROOM_MENTION && !i.doc_id.is_empty())
    {
        let Some(author) = item.detail.clone() else { continue };
        // A group's room, off the group's record of it when it isn't a public one.
        let header = match held_public_header(&state, &author, &item.doc_id).await {
            Ok(Some(h)) => Some(h),
            _ => crate::roster::room_of(&state, &author, &item.doc_id).await.map(|r| r.header),
        };
        if let Some(h) = header {
            if !h.title.trim().is_empty() {
                item.doc_title = Some(h.title.clone());
            }
            item.doc_published_ms = h.genesis_ms;
        }
    }

    // A group row's post, by title, and its group by name: the reader's own journal row of it,
    // which a member's node writes for every group post they may see.
    for item in items.iter_mut() {
        let Some(group) = item
            .group
            .as_deref()
            .and_then(|g| hex::decode(g).ok())
            .and_then(|g| <ringtome_proto::roster::GroupId>::try_from(g).ok())
        else {
            continue;
        };
        // A label or a reply is on the reader's own post; a mention, on its author's.
        let post_author = if item.kind != crate::notifications::KIND_GROUP_MENTIONED {
            root.as_str()
        } else {
            item.author.as_str()
        };
        let post =
            crate::roster::journalled_post(&state, &root, post_author, &item.doc_id, &group).await;
        if let Some((title, published)) = post {
            item.doc_title = Some(title).filter(|t| !t.trim().is_empty());
            item.doc_published_ms = Some(published);
        }
    }
    let groups: std::collections::BTreeSet<String> =
        items.iter().filter_map(|i| i.group.clone()).collect();
    let names = crate::roster::group_names(&state, &groups).await.map_err(AppError::Internal)?;
    for item in items.iter_mut() {
        item.group_name = item.group.as_ref().and_then(|g| names.get(g).cloned());
    }

    Ok(Json(serde_json::json!({ "items": items, "watermark": watermark })))
}

/// How many of the bell's rows the reader has not seen - the dock badge's number
/// (2026-08-28), computed from exactly the rows the bell would show, so the badge and the
/// bell can never disagree.
/// The chat badge's number (Curtis, 2026-09-19): every message said by somebody else in a
/// room this persona is in - their own, or entered and not left - since they last looked
/// at it (the `rooms_seen` register); a room never looked at counts whole. Off the node's
/// room memo, so a room nobody here holds counts nothing, honestly.
async fn unseen_chat_count(
    state: &AppState,
    data: &store::Store,
    root: &str,
) -> Result<u64, AppError> {
    let mut total = 0u64;
    for (author, doc, since) in chat_rooms_with_seen(state, data, root).await? {
        total += crate::chat::unseen_in(state, &author, &doc, since, root)
            .await
            .map_err(AppError::Internal)?;
    }
    Ok(total)
}

/// The rooms the chat badge counts - this persona's own, those entered and not left, and the
/// private chats somebody opened with it that are not requests (2026-09-25: an IM from someone
/// you have placed is yours to hear, joined or not) - each with when the persona last looked at
/// it (`rooms_seen`; 0 for never). One list for the badge and the alerts (attention.rs), so the
/// two can never disagree about which rooms speak.
pub(crate) async fn chat_rooms_with_seen(
    state: &AppState,
    data: &store::Store,
    root: &str,
) -> Result<Vec<(String, String, i64)>, AppError> {
    let mut rooms: Vec<(String, String)> = Vec::new();
    // Every room on the shelf, not the rooms among the newest 500 posts (POLISH_AUDIT item 13,
    // 2026-12-17: a busy poster's older rooms stopped ringing - the chats list was fixed for
    // exactly this on 2026-09-27, and this copy wasn't).
    for p in crate::record::documents::public_rooms(data.db()).await? {
        rooms.push((root.to_string(), hex::encode(p.doc_id)));
    }
    let (joined, left) = rooms_by_standing(data).await?;
    for (author, doc) in joined {
        if !rooms.contains(&(author.clone(), doc.clone())) {
            rooms.push((author, doc));
        }
    }
    for (author, doc) in ims_addressed_to(state, data, root).await? {
        let pair = (author.clone(), doc.clone());
        if rooms.contains(&pair) || left.contains(&pair) {
            continue;
        }
        if !chat_request(state, data, root, &author, &doc).await? {
            rooms.push(pair);
        }
    }
    if rooms.is_empty() {
        return Ok(Vec::new());
    }
    let (seen_rows, _) = data.private_registers(ROOMS_SEEN).all().await?;
    let seen: std::collections::HashMap<String, i64> = seen_rows
        .into_iter()
        .filter_map(|r| r.value.trim().parse::<i64>().ok().map(|ms| (r.key, ms)))
        .collect();
    Ok(rooms
        .into_iter()
        .map(|(author, doc)| {
            let since = seen.get(&format!("{author}:{doc}")).copied().unwrap_or(0);
            (author, doc, since)
        })
        .collect())
}

async fn unread_count(state: &AppState, data: &store::Store, root: &str) -> Result<u64, AppError> {
    let (items, _) = notification_items(state, data, root).await?;
    Ok(items.iter().filter(|i| !i.seen).count() as u64)
}

/// The bell's rows, assembled: derived beside delivered, deduped by the follow-edge rule
/// (present twin, or owned sender), seen-state from the reader's watermark. The mini-card
/// dressing is the handler's own step - the badge count has no use for titles.
/// Somebody this persona has PLACED: their own ledger says a trust or an interest for them.
/// That is what "a relationship" means at this door, and unlike a dial - which the chat
/// machinery itself writes when it pulls a room - nothing but the person writes it.
async fn placed(data: &store::Store, other: &str) -> Result<bool, AppError> {
    let said = |v: Option<&String>| v.is_some_and(|v| !v.trim().is_empty() && v.trim() != "none");
    Ok(data.contacts().await?.into_iter().any(|(root, facts)| {
        root == other && (said(facts.get("trust")) || said(facts.get("interest")))
    }))
}

/// Is this room a chat REQUEST for this persona (Curtis, 2026-09-20)? An IM somebody they
/// have no relationship with opened - nobody they have placed a trust or an interest on -
/// and have not accepted, accepting being joining it. A request rings nothing and syncs
/// nothing; it sits in its own pile until it is answered.
async fn chat_request(
    state: &AppState,
    data: &store::Store,
    root: &str,
    author: &str,
    doc: &str,
) -> Result<bool, AppError> {
    if author == root {
        return Ok(false);
    }
    let Ok(doc_id) = hex::decode(doc).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
        return Ok(false);
    };
    let Ok(doc_id) = doc_id else { return Ok(false) };
    let Some(other) = crate::chat::im_other(state, root, author, &doc_id).await else {
        return Ok(false);
    };
    let (joined, _left) = rooms_by_standing(data).await?;
    if joined.iter().any(|(a, d)| a == author && d == doc) {
        return Ok(false);
    }
    Ok(!placed(data, &other).await?)
}

/// The private register of when this persona first heard each piece of bell news (2026-10-09):
/// key [`bell_news_key`], value the stamp in ms - written once, by whichever of the persona's
/// computers heard it first, and never again. See [`persona_stamp`].
const BELL_FIRST_SEEN: &str = "notifications_first_seen";

/// Names one piece of bell news the same way on every computer: the row's identity and the
/// signed claim of the statement that won it. A re-share of the same post is a new claim, so new
/// news; a re-fold of the same chains is the same claim, so the same key.
fn bell_news_key(kind: &str, author: &str, doc_id: &str, claimed_ms: i64) -> String {
    format!("{kind}|{author}|{doc_id}|{claimed_ms}")
}

/// When the PERSONA first heard of a derived bell row, and whether this computer should say so
/// (Curtis, 2026-10-09: "the time when a message is received is when it's received by any
/// computer in the persona"). `updated_ms` is this computer's arrival - local and never synced
/// (Displayed Time vs. Claimed Time) - while the seen watermark is the persona's, so a computer
/// that joins late, receiving a year of old shares at once, would otherwise read every one of
/// them as newer than a watermark set elsewhere, and show them as minutes old.
///
/// - A row from before node rung 75 has no claim to name it by: arrival, as it always was.
/// - Another computer heard it first: the earlier of its stamp and ours.
/// - Said before THIS computer joined the persona (`joined_ms`, when this node began agenting
///   it) and at or before the watermark: backlog, which the persona's older computers heard and
///   showed - so the claim (receipt-bounded) stands, and nothing is written. That is what keeps a
///   joining computer's catch-up from being a write per old row. Only a computer that joined
///   after the claim may take it: on one that was here all along, a claim under the watermark
///   proves nothing - a share said offline yesterday and arriving today is news (PROJECT_PLAN's
///   One cursor: "clock skew makes a backdated post never read as new").
/// - Otherwise it is this computer's arrival - said to the others when that makes it news here
///   (above the watermark), since this computer is the first to hear it. A row already read here
///   needs no word: it is a row from before the register, which every older computer holds read
///   on its own arrival, and a newer computer reads as backlog.
fn persona_stamp(
    updated_ms: i64,
    claimed_ms: Option<i64>,
    first_heard: Option<i64>,
    watermark: i64,
    joined_ms: i64,
) -> (i64, bool) {
    match (claimed_ms, first_heard) {
        (None, _) => (updated_ms, false),
        (Some(_), Some(heard)) => (heard.min(updated_ms), false),
        (Some(claimed), None) if claimed < joined_ms && claimed <= watermark => {
            (claimed.min(updated_ms), false)
        }
        (Some(_), None) => (updated_ms, updated_ms > watermark),
    }
}

pub(crate) async fn notification_items(
    state: &AppState,
    data: &store::Store,
    root: &str,
) -> Result<(Vec<NotificationItem>, i64), AppError> {
    let derived = crate::notifications::page(&state.node_db, root, NOTIFICATIONS_PAGE)
        .await
        .map_err(AppError::Internal)?;
    let delivered = data.inbox().page(NOTIFICATIONS_PAGE).await?;

    let (regs, _) = data.private_registers("notifications_seen").all().await?;
    let watermark: i64 =
        regs.iter().find(|r| r.key == "watermark").and_then(|r| r.value.parse().ok()).unwrap_or(0);
    let (heard, _) = data.private_registers(BELL_FIRST_SEEN).all().await?;
    // When this computer joined the persona: its backlog is older than this.
    let joined_ms = crate::identity::agented_since(&state.node_db, root).await?;
    let heard: std::collections::HashMap<String, i64> =
        heard.into_iter().filter_map(|r| r.value.parse().ok().map(|ms| (r.key, ms))).collect();
    // What this computer heard first, said once to the persona's other computers - after the
    // rows are built, so a failed write costs a stamp and never the bell.
    let mut first_heard: Vec<(String, i64)> = Vec::new();

    let authors: Vec<String> = derived.iter().map(|r| r.author_root.clone()).collect();
    let bylines =
        crate::profiles::bylines(&state.node_db, &authors).await.map_err(AppError::Internal)?;

    let mut items: Vec<NotificationItem> = derived
        .into_iter()
        .map(|r| {
            let byline = bylines.get(&r.author_root).cloned().unwrap_or_default();
            let news = r.claimed_ms.map(|c| bell_news_key(&r.kind, &r.author_root, &r.doc_id, c));
            let (stamp, say) = persona_stamp(
                r.updated_ms,
                r.claimed_ms,
                news.as_ref().and_then(|k| heard.get(k).copied()),
                watermark,
                joined_ms,
            );
            if let (true, Some(key)) = (say, news) {
                first_heard.push((key, stamp));
            }
            NotificationItem {
                seen: stamp <= watermark,
                stranger: false,
                claimed_name: None,
                doc_id: r.doc_id,
                doc_title: None,
                doc_published_ms: None,
                author_name: byline.name,
                author_avatar: byline.avatar,
                author: r.author_root,
                kind: r.kind,
                trust: r.trust,
                interest: r.interest,
                detail: r.detail,
                group: r.group,
                group_name: None,
                updated_ms: stamp,
            }
        })
        .collect();
    for (key, stamp) in first_heard {
        if let Err(e) = data.private_registers(BELL_FIRST_SEEN).set(&key, &stamp.to_string()).await
        {
            tracing::warn!(root = %root, error = ?e, "could not record when the bell first heard something");
        }
    }
    // `items` is exactly the derived rows at this point, which is what the dedup keys off.
    let delivered = undelivered_twice(&items, delivered);
    // The follow-edge rule, applied at READ (2026-08-27, caught by the deleted-reply case):
    // for a sender the reader now pulls, the derived path owns every fact - including a
    // fact's ABSENCE. A delivered row transcribed back when they were a stranger must not
    // resurface just because its derived twin receded; the twin receding IS the news (the
    // reply was deleted, the edge withdrawn), and the stale envelope would resurrect it.
    // Same sentence as the gate's own ("a second surface for a fact the pull path owns"),
    // applied to the copies that got in before the follow began.
    let mut delivered_unowned = Vec::new();
    // A group invite said no thanks to (roster.rs `decline_handler`) is gone from the bell too.
    let declined = crate::roster::declines(data).await?;
    for n in delivered {
        if n.kind == crate::notifications::KIND_GROUP_INVITE
            && n.doc_id
                .as_deref()
                .is_some_and(|g| crate::roster::turned_down(&declined, g, Some(n.timestamp_ms)))
        {
            continue;
        }
        // A followed sender's delivered row yields to the fold's - except a room mention
        // (CHAT.md, slice 6) and a group invite (plans/GROUPS.md), which no fold derives: the
        // envelope is their only road.
        let envelope_only = n.kind == crate::notifications::KIND_ROOM_MENTION
            || n.kind == crate::notifications::KIND_GROUP_INVITE;
        if envelope_only
            || !crate::net::subscriptions::follows(&state.node_db, root, &n.sender_root)
                .await
                .map_err(AppError::Internal)?
        {
            delivered_unowned.push(n);
        }
    }
    // A delivered sender the reader DIALS - trusts, say, without reading - is known, not a
    // stranger (Curtis, 2026-09-05: "we KNOW who they are ... we're just not interested"):
    // the row wears their byline, since a dial fetches them, and drops the stranger word.
    let mut known: std::collections::BTreeSet<String> = Default::default();
    for n in &delivered_unowned {
        if crate::net::subscriptions::dials(&state.node_db, root, &n.sender_root)
            .await
            .map_err(AppError::Internal)?
        {
            known.insert(n.sender_root.clone());
        }
    }
    let known_bylines =
        crate::profiles::bylines_healed(state, &known.iter().cloned().collect::<Vec<_>>())
            .await
            .map_err(AppError::Internal)?;
    items.extend(delivered_unowned.into_iter().map(|n| NotificationItem {
        seen: n.timestamp_ms <= watermark,
        stranger: !known.contains(&n.sender_root),
        // The delivered path's inbox rows collapse per (sender, kind) by design - a bounded
        // pool cannot key on every object a stranger might mention - but the evidence names
        // its document, so a murmur carries its MOST RECENT share's doc (2026-08-25):
        // "which post" beats "some post", and the collapse semantics are unchanged.
        doc_id: n.doc_id.unwrap_or_default(),
        // The one thing a stranger's row says out loud - and the ONLY name on it, since
        // nothing has been fetched about them. A known sender's byline is the cache's.
        claimed_name: n.display_name,
        author_name: known_bylines.get(&n.sender_root).and_then(|b| b.name.clone()),
        author_avatar: known_bylines.get(&n.sender_root).and_then(|b| b.avatar.clone()),
        author: n.sender_root,
        kind: n.kind,
        trust: n.trust,
        interest: n.interest,
        detail: n.detail,
        group: None,
        group_name: None,
        doc_title: None,
        doc_published_ms: None,
        updated_ms: n.timestamp_ms,
    }));
    // The rows nobody is shown, dropped HERE rather than in the bell's handler (2026-09-25)
    // so the dock badge, the bell and the desktop alerts all read one list: the handler-only
    // version let the badge count rows the bell hid, which "mark all read" could not clear.
    // A chat request rings nothing (Curtis, 2026-09-20): the word that somebody wants to
    // talk belongs in the chats column's own pile, where it can be answered, and not in a
    // bell that says something happened in a conversation this persona never agreed to.
    // ...and a private chat's POST never rings either, request or not: "they mentioned you
    // in a post" pointing at the plumbing of a chat is news about nothing. What the chat
    // says rings, through the room mention, once the chat is somebody's to hear.
    let mut quiet: Vec<usize> = Vec::new();
    for (at, item) in items.iter().enumerate() {
        if item.doc_id.is_empty() {
            continue;
        }
        if item.kind == crate::notifications::KIND_ROOM_MENTION {
            let Some(author) = item.detail.clone() else { continue };
            if chat_request(state, data, root, &author, &item.doc_id).await? {
                quiet.push(at);
            }
            continue;
        }
        if item.kind == crate::notifications::KIND_MENTIONED
            && held_public_header(state, &item.author, &item.doc_id).await?.is_some_and(|h| h.im)
        {
            quiet.push(at);
        }
    }
    for at in quiet.into_iter().rev() {
        items.remove(at);
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.updated_ms));
    items.truncate(NOTIFICATIONS_PAGE as usize);
    Ok((items, watermark))
}

/// The follow-edge rule, applied after the fact: **where the derived path already carries a
/// fact, the delivered copy of it is not shown.**
///
/// The gate enforces "a follow-edge produces no inbox row, ever" at transcription, which is the
/// only moment it can - but the relationship outlives the moment. A stranger knocks, their
/// notice is transcribed correctly, and then you follow them back; now you sync the very chain
/// the envelope was quoting, the fold derives its own row, and the reader sees the same event
/// twice - once with a byline and once as "(stranger)". That is not two facts.
///
/// The derived row wins, and not by coincidence of ordering: it is folded from the author's own
/// chain under the sync gate rather than transcribed from a stranger's envelope, it is current
/// where the envelope is a snapshot of whatever they claimed when they knocked, and it carries
/// the byline that answering the door is what buys.
///
/// `seen` is a single time watermark rather than per-row state, so dropping a row cannot strand
/// an unread marker (Seen-state, on the handler).
fn undelivered_twice(
    derived: &[NotificationItem],
    delivered: Vec<crate::inbox::Notice>,
) -> Vec<crate::inbox::Notice> {
    let known: std::collections::HashSet<(&str, &str)> =
        derived.iter().map(|i| (i.author.as_str(), i.kind.as_str())).collect();
    delivered
        .into_iter()
        .filter(|n| !known.contains(&(n.sender_root.as_str(), n.kind.as_str())))
        .collect()
}

/// Mark this identity as served by this node and publish its serving record. This is the
/// publication *act*: until it happens, the identity is dark - no record exists anywhere.
async fn serve_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<ServeResponse>, AppError> {
    super::serving::mark_served(&state, &session.account.id, &root).await?;
    Ok(Json(ServeResponse { served: true }))
}

#[derive(Deserialize)]
struct RevokeRequest {
    disposition: String,
    /// Where the cut-point falls, repudiation only: "now" (default) anchors the target's
    /// current heads - it was you until this moment; "genesis" anchors nothing - it was never
    /// you, and no history is credited.
    cut: Option<String>,
}

#[derive(Serialize)]
struct RevokeResponse {
    entry_hash: String,
}

/// Revoke a key in this identity's tree ("retirement" or "repudiation"). The statement lands on
/// this node's identity chain and reaches other nodes via sync, whose gates enforce it.
async fn revoke_key_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, target)): Path<(String, String)>,
    Json(req): Json<RevokeRequest>,
) -> Result<Json<RevokeResponse>, AppError> {
    crate::auth::keys::identity_by_browser(&session)?;
    let disposition = match req.disposition.as_str() {
        "retirement" => ringtome_proto::Disposition::Retirement,
        "repudiation" => ringtome_proto::Disposition::Repudiation,
        other => {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.unknown-disposition-other-retirement-repudiation",
                "unknown disposition {other:?} (retirement | repudiation)",
                other = other
            )));
        }
    };
    let cut = match (req.cut.as_deref(), disposition) {
        (None | Some("now"), _) => super::Cut::Now,
        (Some("genesis"), ringtome_proto::Disposition::Repudiation) => super::Cut::Genesis,
        (Some("genesis"), ringtome_proto::Disposition::Retirement) => {
            // A retirement IS the honoring of history - "it was never me" contradicts it.
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.cut-genesis-only-applies-to",
                "cut \"genesis\" only applies to repudiation"
            )));
        }
        (Some(other), _) => {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.unknown-cut-other-now-genesis",
                "unknown cut {other:?} (now | genesis)",
                other = other
            )));
        }
    };
    let entry_hash =
        super::revoke_key(&state, &session.account.id, &root, &target, disposition, cut).await?;
    Ok(Json(RevokeResponse { entry_hash }))
}

#[derive(Serialize)]
struct KeyInfo {
    pubkey: String,
    status: &'static str,
    rank_path: Vec<u64>,
    /// The key's device name (PROJECT_PLAN, Device Names) - a private label, absent when
    /// unnamed. Rendering only: the pubkey is always alongside, because names are pointers,
    /// never authority.
    name: Option<String>,
    /// What THIS node may do about the key, decided here so the client never re-derives
    /// authority: "self" (it is this node's own active leaf - self-retirement only), "senior"
    /// (this node is strictly senior to an active key - lock out, or have it leave), absent
    /// otherwise. Display gating only; the revoke route re-checks on POST.
    #[serde(skip_serializing_if = "Option::is_none")]
    removal: Option<&'static str>,
}

#[derive(Serialize)]
struct CrownResponse {
    root_pubkey: String,
    keys: Vec<KeyInfo>,
    forks: usize,
}

/// The identity's resolved key tree: every known key with its status and rank path, plus a fork
/// count (any nonzero value is evidence of key duplication or compromise).
#[derive(serde::Serialize)]
struct PublishResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    post_id: Option<String>,
    /// The publish is scheduled for this moment (PUBLISH.md): nothing public exists yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    scheduled_for: Option<i64>,
    /// The stamp the post displays under - its claimed date if one was claimed, else now -
    /// so the composer's fresh card wears the right date without waiting for the journal.
    #[serde(skip_serializing_if = "Option::is_none")]
    published_ms: Option<i64>,
    /// The claim itself, when there was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    dated_ms: Option<i64>,
    /// Media still preparing (or failed): the modal's list. Present only with a 202.
    #[serde(skip_serializing_if = "Option::is_none")]
    baking: Option<Vec<crate::record::bake::BakeItem>>,
    /// A future date was asked of a post already live, which publishes now and keeps the date it
    /// carries (plans/ONE_PUBLISH.md, ruling 2): the bar says so.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    date_kept: bool,
}

/// Publish a note: mint (or extend) its public post. The deliberate act the whole membrane
/// rests on - there is no flag to set, only this call to make.
/// A reply's target, as the publish request names it (PROJECT_PLAN's Replies slice 1).
#[derive(serde::Deserialize, Default)]
struct PublishRequest {
    reply_to: Option<ReplyRef>,
    /// The author's no-shares-no-replies wish (PROJECT_PLAN's Post visibility): set at publish, carried
    /// forward on re-publication like the reply link.
    settled: Option<bool>,
    /// Trusted readers only (PROJECT_PLAN's Post visibility slice 2), carried the same way.
    trusted_only: Option<bool>,
    /// The audience (PROJECT_PLAN's Contact tags, ruling 4): a contact tag - "family" - the
    /// sealed post is for, instead of everyone the author trusts. Implies the seal. Kept
    /// on the draft, noted beside the key on this node, never on the wire. `""` clears.
    audience: Option<String>,
    /// The browser's `getTimezoneOffset()` at publish (PUBLISH.md): the preferred date is
    /// the author's LOCAL claim, and this is what makes it one stamp for every reader.
    tz_offset_min: Option<i32>,
    /// A ROOM (CHAT.md, ruling 1): publish this Marquee draft as a chat room - its title
    /// the name, its words the description. Once a room, always a room.
    room: Option<bool>,
    /// An IM (CHAT.md, ruling 12): this room is a two-person chat, sealed to the one
    /// person its words name. Said once, at the mint; the header carries it after that.
    im: Option<bool>,
    /// A public group (plans/PUBLIC_GROUPS.md, slice 2): post this in public as the group's -
    /// the poster's own public post, which their lane for the group then claims. Open posts only.
    as_group: Option<String>,
}

#[derive(serde::Deserialize)]
struct ReplyRef {
    author: String,
    doc_id: String,
}

/// Has this draft already published as an IM (CHAT.md, ruling 12)? The draft's
/// `published_as` memo names the post; the post's own signed header says what it is. A
/// draft that has never published is not one yet, whatever this request asks for.
async fn already_im(
    state: &AppState,
    data: &store::Store,
    root: &str,
    doc_id: &[u8; 16],
) -> Result<bool, AppError> {
    let Some(post) = data
        .annotations()
        .field(doc_id, store::PUBLISHED_AS)
        .await?
        .and_then(|v| hex::decode(v).ok())
        .and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
    else {
        return Ok(false);
    };
    Ok(held_public_header(state, root, &hex::encode(post)).await?.is_some_and(|h| h.im))
}

/// The PARENT's own held header, mirror shelf first, fragment shelf second - the shared
/// lookup for every honest door that must honor the header's own flags.
pub(crate) async fn held_public_header(
    state: &AppState,
    author_hex: &str,
    doc_hex: &str,
) -> Result<Option<ringtome_proto::registry::DocHeaderPlain>, AppError> {
    if let Ok(Some(db)) = state.user_dbs.get(author_hex).await {
        if let Ok(doc) = hex::decode(doc_hex) {
            if let Ok(doc) = <[u8; 16]>::try_from(doc.as_slice()) {
                if let Some(entry) =
                    crate::record::documents::public_header_entry(&db, &doc).await?
                {
                    if let ringtome_proto::Payload::Inline(payload) = &entry.entry().payload {
                        if let Ok(h) = ringtome_proto::registry::DocHeaderPlain::decode(payload) {
                            return Ok(Some(h));
                        }
                    }
                }
            }
        }
    }
    crate::fragments::held_header(&state.node_db, author_hex, doc_hex)
        .await
        .map_err(AppError::Internal)
}

/// The sealing key's node memo for one post minted from `draft` (PROJECT_PLAN's Post visibility
/// slice 2b): the key, its audience and members, under the post's id and every twin's. Written at
/// the mint by `after_posted`, and on the persona's OTHER computers by `memo_own_keys` - the draft's
/// copy of the key reaches every one of them, and this is what makes it a key they can use.
pub(crate) async fn memo_post_key(
    state: &AppState,
    data: &store::Store,
    root: &str,
    draft_id: &[u8; 16],
    post_id: [u8; 16],
) {
    let root = root.to_string();
    let doc_id = *draft_id;
    // The sealing key's node memo (PROJECT_PLAN's Post visibility slice 2b): the author's node
    // remembers at mint so the body door and the key lane answer without a
    // private-chain read per request. Best-effort: the draft's copy is durable.
    // Whenever the draft HOLDS a key, not only when this request said trusted-only: the
    // wish is carried on re-publication and the edit flow never repeats it, and gating on
    // the request left the fresh twin an edit re-baked with no key memo - the picture
    // 404'd for its own author (Curtis, 2026-09-03; the twins acceptance now edits).
    if let Ok(Some(k)) = data.annotations().field(&doc_id, store::TRUSTED_KEY).await {
        if let Some(key) =
            hex::decode(&k).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        {
            if let Err(e) =
                crate::postkeys::remember_own(&state.node_db, &root, &hex::encode(post_id), &key)
                    .await
            {
                tracing::warn!(error = ?e, "post key memo write failed");
            }
            // The audience beside the key (Contact tags, ruling 4): the draft's tag, or none.
            // "Onward" (ruling 7) is no audience - the header carries it, and the gate's
            // list is the trust list as for any plain sealed post.
            let audience =
                data.annotations().field(&doc_id, store::AUDIENCE).await.ok().flatten().filter(
                    |a| !a.trim().is_empty() && a.trim() != crate::postkeys::ONWARD_AUDIENCE,
                );
            if let Err(e) = crate::postkeys::set_audience(
                &state.node_db,
                &root,
                &hex::encode(post_id),
                audience.as_deref(),
            )
            .await
            {
                tracing::warn!(error = ?e, "post audience memo write failed");
            }
            // The post's own audience (ruling 5): the people its user cards name, minus the
            // author, noted for the post and for every twin the door may be asked about.
            let members: Vec<String> =
                if audience.as_deref() == Some(crate::postkeys::MENTIONED_AUDIENCE) {
                    draft_mentions(data, &doc_id)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(hex::encode)
                        .filter(|m| m != &root)
                        .collect()
                } else {
                    Vec::new()
                };
            if audience.as_deref() == Some(crate::postkeys::MENTIONED_AUDIENCE) {
                if let Err(e) = crate::postkeys::set_members(
                    &state.node_db,
                    &root,
                    &hex::encode(post_id),
                    &members,
                )
                .await
                {
                    tracing::warn!(error = ?e, "post audience members memo write failed");
                }
            }
            // The twins seal under the same key: memo it under THEIR ids too,
            // so the key doors (HTTP and WantKey alike) answer for a picture
            // exactly as they answer for the words.
            if let Ok(Some(entry)) =
                crate::record::documents::public_header_entry(data.db(), &post_id).await
            {
                if let ringtome_proto::Payload::Inline(payload) = &entry.entry().payload {
                    if let Ok(h) = ringtome_proto::registry::DocHeaderPlain::decode(payload) {
                        for r in &h.refs {
                            if let Err(e) = crate::postkeys::remember_own(
                                &state.node_db,
                                &root,
                                &hex::encode(r),
                                &key,
                            )
                            .await
                            {
                                tracing::warn!(error = ?e, "twin key memo write failed");
                            }
                            if let Err(e) = crate::postkeys::set_audience(
                                &state.node_db,
                                &root,
                                &hex::encode(r),
                                audience.as_deref(),
                            )
                            .await
                            {
                                tracing::warn!(error = ?e, "twin audience memo write failed");
                            }
                            if audience.as_deref() == Some(crate::postkeys::MENTIONED_AUDIENCE) {
                                if let Err(e) = crate::postkeys::set_members(
                                    &state.node_db,
                                    &root,
                                    &hex::encode(r),
                                    &members,
                                )
                                .await
                                {
                                    tracing::warn!(error = ?e, "twin audience members memo write failed");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The fold's leg for `memo_own_keys`: on a computer hosting the persona, whenever the drafts'
/// private meta (`DOC_META_PRIVATE`, where a draft's key and its `published_as` live) has moved
/// since the leg last ran - and once per persona per process, so an upgraded computer mends
/// itself at its first fold. Between those, every fold retries the posts whose members it couldn't
/// yet say (`memo_own_keys`, 2026-10-31): the draft text they come from arrives on its own
/// schedule, and nothing on the meta chain moves when it does.
pub(crate) async fn own_keys_leg(state: &AppState, root: &str) {
    type Pending = Vec<([u8; 16], [u8; 16])>;
    static SEEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
        std::sync::LazyLock::new(Default::default);
    static PENDING: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Pending>>,
    > = std::sync::LazyLock::new(Default::default);
    if !crate::identity::is_agented(&state.node_db, root).await.unwrap_or(false) {
        return;
    }
    let Ok(chains) = crate::net::frontier::memo_chains(&state.node_db, root).await else { return };
    let mark: u64 = chains
        .iter()
        .filter(|c| c.1 == ringtome_proto::registry::service::DOC_META_PRIVATE)
        .map(|c| c.4 + 1)
        .sum();
    let pending: Pending =
        PENDING.lock().map(|p| p.get(root).cloned().unwrap_or_default()).unwrap_or_default();
    if SEEN.lock().map(|s| s.get(root) == Some(&mark)).unwrap_or(false) {
        if pending.is_empty() {
            return;
        }
        let Ok(data) = store::open_agented(state, root).await else { return };
        let mut still = Pending::new();
        for (draft, post) in pending {
            memo_post_key(state, &data, root, &draft, post).await;
            if members_unsaid(state, &data, root, &draft, &post).await {
                still.push((draft, post));
            }
        }
        if let Ok(mut p) = PENDING.lock() {
            p.insert(root.to_string(), still);
        }
        return;
    }
    let Ok(data) = store::open_agented(state, root).await else { return };
    match memo_own_keys(state, &data, root).await {
        Ok((_, unsaid)) => {
            if let Ok(mut seen) = SEEN.lock() {
                seen.insert(root.to_string(), mark);
            }
            if let Ok(mut p) = PENDING.lock() {
                p.insert(root.to_string(), unsaid);
            }
        }
        Err(e) => {
            tracing::warn!(root = %root, error = ?e, "remembering this persona's own keys failed")
        }
    }
}

/// A post sealed to the people its draft mentions whose members this node has no record of: the
/// memo was written before the draft's text arrived, or its audience, and said nobody.
async fn members_unsaid(
    state: &AppState,
    data: &store::Store,
    root: &str,
    draft: &[u8; 16],
    post: &[u8; 16],
) -> bool {
    let mentioned = data
        .annotations()
        .field(draft, store::AUDIENCE)
        .await
        .ok()
        .flatten()
        .is_some_and(|a| a.trim() == crate::postkeys::MENTIONED_AUDIENCE);
    mentioned
        && crate::postkeys::members(&state.node_db, root, &hex::encode(post))
            .await
            .is_ok_and(|m| m.is_empty())
}

/// The persona's own sealing keys, from its own drafts, on a computer that hosts it (2026-10-07:
/// Curtis's desktop "can't see any of the content that HorseDrawingTycoon sealed - none of the
/// chats, none of the sealed posts"). The key memo was written only where a post was minted, and
/// `idface::key_for` reads only the memo - so every sealed post and room made on one computer was
/// shut to the persona on all its others, though the draft carrying the key had synced to them.
/// Each published draft that holds a key and whose post this node has no key for gets the mint's
/// memo now. Run by the fold, so it follows the private chains in.
///
/// And each whose members are unsaid gets it again (2026-10-31, `chat_siblings` failing a run in
/// three): the members are the draft text's mentions, and the meta could arrive ahead of the
/// text. The memo then named nobody, and with the key already noted it was never written again. A chat
/// opened on the persona's other computer named nobody on the far end: the chats list couldn't say
/// who it was with, and the room pull never asked after the other person's lines. Returned with
/// the posts still unsaid, which the leg retries as the text comes in.
pub(crate) async fn memo_own_keys(
    state: &AppState,
    data: &store::Store,
    root: &str,
) -> Result<(usize, Vec<([u8; 16], [u8; 16])>), AppError> {
    let mut noted = 0;
    let mut unsaid = Vec::new();
    for (draft, key) in data.annotations().docs_with_field(store::TRUSTED_KEY).await? {
        if key.trim().is_empty() {
            continue;
        }
        let Some(post) = data
            .annotations()
            .field(&draft, store::PUBLISHED_AS)
            .await?
            .and_then(|p| hex::decode(p.trim()).ok())
            .and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
        else {
            continue;
        };
        // Its own memo, not a key the lane handed this node while the draft was on its way
        // (2026-11-10): that one says nothing of the audience, and the draft's word replaces it.
        if crate::postkeys::own(&state.node_db, root, &hex::encode(post))
            .await
            .map_err(AppError::Internal)?
            && !members_unsaid(state, data, root, &draft, &post).await
        {
            continue;
        }
        memo_post_key(state, data, root, &draft, post).await;
        noted += 1;
        if members_unsaid(state, data, root, &draft, &post).await {
            unsaid.push((draft, post));
        }
    }
    if noted > 0 {
        tracing::info!(root = %root, posts = noted, unsaid = unsaid.len(), "remembered this persona's own sealing keys from its drafts");
    }
    Ok((noted, unsaid))
}

/// Everything a mint owes after the header lands (PUBLISH.md lifted this out of the publish
/// handler so the scheduled-publish sweep owes exactly the same): the reply's pins and
/// comment notice, the sealing key's node memo, the draft's annotations restated in public,
/// and the schedule mark cleared.
pub(crate) async fn after_posted(
    state: &AppState,
    data: &store::Store,
    root: &str,
    draft_id: &[u8; 16],
    post_id: [u8; 16],
    reply: Option<crate::record::documents::ReplyLinks>,
    // The mint flags ride along for symmetry with the handler; nothing here reads them
    // any more - the key memo asks the draft, not the request.
    flags: crate::record::documents::PublishFlags,
) -> Result<(), AppError> {
    let doc_id = *draft_id;
    let state = state.clone();
    let root = root.to_string();
    // A web address (plans/WEB_ADDRESSES.md) for a post a reader arrives at from the web: not a
    // reply, a room, a line said in one, or a sealed post, whose title is for trusted readers.
    let pathed = (reply.is_none() && !flags.room && !flags.im && !flags.trusted_only)
        .then(|| flags.dated_ms.unwrap_or_else(crate::clock::now_ms));
    // The pins: a reply IS a recommendation (PROJECT_PLAN's Replies, Curtis's ruling) - the
    // parent and the thread root are shared outright, ordinary pointers, crowd
    // counts and all. Deduped when the parent is the root; your OWN posts pin
    // nothing (they are already yours to serve, and a persona does not rebroadcast
    // itself). Best-effort: the reply is on the chain either way, and a failed pin
    // is re-mintable by sharing - a pin failure must not unsay the words.
    if let Some((parent, root_link)) = reply {
        let self_root = hex_fixed::<32>(&root, "root")?;
        // The parent pin is QUIET (announce: false): the comment notice below is
        // the same act said properly. The root pin - the nested case's second
        // pointer - announces as an ordinary share when the root's author is
        // somebody ELSE (for them the news IS "your post got passed along"), and
        // stays quiet when the parent's author owns the root too (Curtis,
        // 2026-08-29: answering someone's reply in their own thread rang them
        // twice - "replied" and "shared" - for one act).
        for (author, doc, announce) in
            [(parent.0, parent.1, false), (root_link.0, root_link.1, root_link.0 != parent.0)]
        {
            if author == self_root || (announce && (author, doc) == parent) {
                continue;
            }
            if let Err(e) = share_one(&state, data, &root, author, doc, announce).await {
                tracing::warn!(author = %hex::encode(author), error = ?e,
                    "a reply's pin did not mint; the reply stands, share by hand");
            }
        }
        // The comment notice (PROJECT_PLAN's Replies slice 4): first-class, to the PARENT's
        // author, carrying the reply's own signed header as evidence - the claim
        // verify_claim checks against the recipient's name. Best-effort like the
        // pins: the reply is on the chain either way. The follow-edge gate at the
        // recipient drops this when they already pull us (the derived fold speaks
        // there), so queueing unconditionally is correct, not chatty.
        if parent.0 != self_root {
            match crate::record::documents::public_header_entry(data.db(), &post_id).await {
                Ok(Some(entry)) => {
                    let parent_hex = hex::encode(parent.0);
                    match data
                        .notices()
                        .seal(
                            &parent.0,
                            &entry,
                            ringtome_proto::deliver::notice_kind::COMMENT,
                            state.config.pow_requested_bits,
                        )
                        .await
                    {
                        Ok(envelope) => {
                            if let Err(e) =
                                crate::outbox::queue(&state.node_db, &root, &parent_hex, &envelope)
                                    .await
                            {
                                tracing::warn!(author = %parent_hex, error = ?e,
                                    "could not queue a comment notice");
                            }
                        }
                        Err(e) => tracing::warn!(author = %parent_hex, error = ?e,
                            "could not seal a comment notice"),
                    }
                }
                Ok(None) => {
                    tracing::warn!("the reply's own header is not readable; no comment notice")
                }
                Err(e) => tracing::warn!(error = ?e,
                    "could not read the reply's header for its comment notice"),
            }
            // Knock now, the share path's eager idiom.
            let eager = state.clone();
            tokio::spawn(async move {
                if let Err(e) = crate::outbox::sweep(eager).await {
                    tracing::debug!(error = ?e, "eager comment-notice delivery failed");
                }
            });
        }
    }
    memo_post_key(&state, data, &root, &doc_id, post_id).await;
    // The draft's annotations, restated in public about the new post (PROJECT_PLAN's Public annotations
    // slice 1) - best-effort, like the pins: a label must not unsay the words.
    {
        let self_root = hex_fixed::<32>(&root, "root")?;
        match replicate_annotations(
            &state,
            data,
            &self_root,
            &doc_id,
            &post_id,
            flags.seal_of,
            pathed,
        )
        .await
        {
            Ok(mentions) => mention_notices(&state, data, &root, mentions).await,
            Err(e) => tracing::warn!(error = ?e, "annotation replication failed; the post stands"),
        }
    }
    // The schedule mark, if this mint fulfilled one, is spent, and so is word of a refused one.
    if let Err(e) = crate::publication::posted(data, &doc_id).await {
        tracing::warn!(error = ?e, "could not spend the draft's plan; the post stands");
    }
    Ok(())
}

#[derive(Deserialize, Default)]
struct BookRolloutRequest {
    #[serde(default)]
    settled: bool,
    #[serde(default)]
    trusted_only: bool,
    /// The asking device's zone (`Date.getTimezoneOffset()`), which the pages' and the title
    /// page's claimed dates resolve in - the publish door's rule, carried into the background.
    #[serde(default)]
    tz_offset_min: i32,
    /// Into one of the author's groups, for its members alone (plans/GROUPS.md, books in groups).
    #[serde(default)]
    group: Option<String>,
    /// In public as a public group (plans/PUBLIC_GROUPS.md).
    #[serde(default)]
    as_group: Option<String>,
}

#[derive(Serialize)]
struct BookRolloutResponse {
    status: &'static str,
}

/// Ask for a rollout (PROJECT_PLAN's Books, ruling 8): the plan lands on the persona's private kv naming
/// THIS device's leaf as the one that mints - so two devices cannot race - and the
/// book-rollout sweep carries it out in the background. The Publish column polls the plan.
async fn book_rollout_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, bucket)): Path<(String, String)>,
    Json(req): Json<BookRolloutRequest>,
) -> Result<Json<BookRolloutResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let (facts, _) = data.private_registers(crate::books::BOOKS_KV).all().await?;
    let on = facts
        .iter()
        .find(|r| r.key == bucket)
        .and_then(|r| serde_json::from_str::<serde_json::Value>(&r.value).ok())
        .and_then(|v| v.get("mode").and_then(|m| m.as_str()).map(|m| m == "book"))
        .unwrap_or(false);
    if !on {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.this-notebook-is-not-switched",
            "this notebook is not switched to publish as a book"
        )));
    }
    // Where it goes, asked now and kept by the notebook at its first rollout (books.rs): a group
    // the author is in, for its members, or in public as a public group - by the rules every road
    // reads (crate::publication).
    let group = req.group.as_deref().filter(|g| !g.is_empty());
    let as_group = req.as_group.as_deref().filter(|g| !g.is_empty());
    let to = crate::publication::To::of(group, as_group)?;
    let asked =
        crate::publication::Asked { sealed: req.trusted_only, book: true, ..Default::default() };
    crate::publication::refuse(&to, asked)?;
    crate::publication::admit(&state, &root, &to).await?;
    let plan = serde_json::json!({
        "by": data.leaf_hex(),
        "status": "pending",
        "settled": req.settled,
        "trusted_only": req.trusted_only,
        "tz_offset_min": req.tz_offset_min,
        "total": 0,
        "done": 0,
        "group": group,
        "as_group": as_group,
    });
    data.private_registers(crate::books::ROLLOUT_KV).set(&bucket, &plan.to_string()).await?;
    Ok(Json(BookRolloutResponse { status: "pending" }))
}

/// Take a book down whole (PROJECT_PLAN's Books, slice 5): the book, its pages, its updates.
async fn book_takedown_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, bucket)): Path<(String, String)>,
) -> Result<Json<crate::books::Takedown>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let took = crate::books::take_down(&state, &data, &root, &bucket).await.map_err(|e| {
        if e.downcast_ref::<crate::books::NoPublishedBook>().is_some() {
            AppError::BadRequest(crate::msg!(
                "identity.routes.this-notebook-has-no-published",
                "this notebook has no published book"
            ))
        } else {
            AppError::Internal(e)
        }
    })?;
    Ok(Json(took))
}

/// Resolve a reply's links from the PARENT's own held header: the mirror's public shelf
/// first (a followed or visited persona), the fragment shelf second (a post met as a
/// share). The thread root is the parent's own claim when the parent is itself a reply,
/// else the parent - parent-plus-root, never the ancestor path. A parent this computer
/// does not hold refuses with words: a reply minted blind could neither copy the root
/// claim nor honor the pin.
/// The parent's key when the parent is sealed (PROJECT_PLAN's Replies under the author's
/// seal): from the memo, else over the key lane; a sealed parent this node cannot open
/// refuses the reply. `None` for an open parent.
async fn sealed_parent_key(
    state: &AppState,
    parent: &([u8; 32], [u8; 16]),
    replier_hex: &str,
) -> Result<Option<[u8; 32]>, AppError> {
    let (author, doc) = parent;
    let author_hex = hex::encode(author);
    if crate::idface::sealed_here(state, &author_hex, doc).await != Some(true) {
        return Ok(None);
    }
    let key = crate::idface::key_for(state, &author_hex, doc, replier_hex, None).await;
    match key {
        Some(k) => Ok(Some(k)),
        None => Err(AppError::BadRequest(crate::msg!(
            "identity.routes.cant-reply-to-words-you-cant-read",
            "you can't reply to words the author doesn't share with you"
        ))),
    }
}

async fn resolve_reply_link(
    state: &AppState,
    parent: &ReplyRef,
) -> Result<crate::record::documents::ReplyLinks, AppError> {
    let author = hex_fixed::<32>(&parent.author, "reply author root")?;
    let doc = hex_fixed::<16>(&parent.doc_id, "reply doc id")?;
    let author_hex = hex::encode(author);
    let doc_hex = hex::encode(doc);
    let header = match state.user_dbs.get(&author_hex).await {
        Ok(Some(db)) => match crate::record::documents::public_header_entry(&db, &doc).await? {
            Some(entry) => match &entry.entry().payload {
                ringtome_proto::Payload::Inline(payload) => {
                    ringtome_proto::registry::DocHeaderPlain::decode(payload).ok()
                }
                _ => None,
            },
            None => None,
        },
        _ => None,
    };
    let mut header = match header {
        Some(h) => Some(h),
        None => crate::fragments::held_header(&state.node_db, &author_hex, &doc_hex)
            .await
            .map_err(AppError::Internal)?,
    };
    // A peek follows the eye (PROJECT_PLAN's Peeks, ruling 5): the parent of a reply to a peeked author
    // is fetched by id over the fragment road, right now, rather than refused.
    if header.is_none()
        && crate::idface::peek_held(state, &author_hex).await
        && crate::idface::peek_room(state, &author_hex).await
    {
        crate::fragments::fetch_post(state, &author_hex, &author, &doc).await;
        header = crate::fragments::held_header(&state.node_db, &author_hex, &doc_hex)
            .await
            .map_err(AppError::Internal)?;
    }
    let Some(header) = header else {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.cant-reply-to-a-post",
            "can't reply to a post this computer doesn't hold, so visit it first"
        )));
    };
    // The author's wish, honored at the honest door (PROJECT_PLAN's Post visibility): a settled post takes
    // no replies, and the refusal has words rather than a quietly orphaned comment.
    if header.settled {
        return Err(AppError::BadRequest(crate::msg!(
            "postpage.the-author-settled-this",
            "the author turned off comments for this post"
        )));
    }
    // A room takes no replies (CHAT.md; Curtis, 2026-09-18): the conversation is the room's
    // own chains, said inside it - a reply to the post would be a thread beside the room.
    if header.format == Some(ringtome_proto::registry::doc_format::ROOM) {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-room-takes-no-replies",
            "say it in the room instead"
        )));
    }
    let parent_link = (author, doc);
    let root_link = header.thread_root.unwrap_or(parent_link);
    Ok((parent_link, root_link))
}

/// A drawing about to publish, by either door (this one, or a group's): its title, the version it
/// publishes, and its claimed date.
pub(crate) struct DrawingDraft {
    pub title: String,
    pub head: Option<String>,
    pub dated_ms: Option<i64>,
    /// A future date asked of a live drawing, which keeps the date it carries.
    pub date_kept: bool,
}

/// Check that `doc_id` is a drawing and read what its publish needs. The date is resolved as
/// Writer's publish resolves it (PUBLISH.md): a claim in the past dates the post; a future one is
/// a schedule, which drawings do not have. Not for want of a painter (drawing_paint.rs could make
/// the picture on the day): Curtis kept the refusal (2026-10-18) when asked.
pub(crate) async fn drawing_draft(
    session: &Session,
    data: &store::Store,
    doc_id: &[u8; 16],
    tz_offset_min: i32,
    // The post the drawing already is where it's going, and its date (crate::publication's
    // `Shape::live`): an edit of a live drawing publishes now, keeping it.
    live: Option<Option<i64>>,
) -> Result<DrawingDraft, AppError> {
    use crate::record::documents::Format;
    let docs = data.documents();
    let doc = docs.one(doc_id).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!("identity.routes.no-such-drawing", "no such drawing"))
    })?;
    // Before the mint, as the words' door does (made_with.rs).
    crate::made_with::mark(session, data, doc_id).await?;
    if doc.display_head().map(|h| Format::from_wire(h.header.format)) != Some(Format::Drawing) {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.only-a-drawing-publishes-here",
            "only a drawing publishes by this door"
        )));
    }
    let title = docs.resolved(&doc).await?.title;
    let head = doc.display_head().map(|v| hex::encode(v.hash));
    let claimed = crate::publication::claimed(data, doc_id, tz_offset_min).await?;
    let shape = crate::publication::Shape { live, ..Default::default() };
    // A drawing takes no schedule (Curtis kept the refusal, 2026-10-18).
    let crate::publication::When::Now { dated_ms, kept: date_kept } =
        crate::publication::when(claimed, shape, crate::clock::now_ms())?
    else {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-drawing-cant-be-scheduled",
            "a drawing can't be scheduled yet, so clear its date or give it one that has passed"
        )));
    };
    Ok(DrawingDraft { title, head, dated_ms, date_kept })
}

/// The page's flattened picture of a drawing, given the laundering every picture gets - decode,
/// re-encode, never trust the bytes - and refused unless it comes out a still.
pub(crate) async fn launder_drawing(picture: Bytes) -> Result<crate::media::Ingested, AppError> {
    let bytes = picture.to_vec();
    let ingested =
        crate::media::lane::crush(move || crate::media::crush_with_progress(&bytes, &|_| {}))
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("drawing crush task: {e}")))?
            .map_err(|e| {
                AppError::BadRequest(crate::msg!(
                    "record.store.that-picture-didnt-work",
                    "that picture didn't work: {e}",
                    e = e
                ))
            })?;
    if ingested.format != crate::record::documents::Format::Avif {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-drawing-is-a-still-picture",
            "a drawing publishes as a still picture"
        )));
    }
    Ok(ingested)
}

/// A drawing's post: Marquee words that are its picture, at `target`. The alt text is the title,
/// kept to what Marquee's `![...]` holds without a question.
pub(crate) fn drawing_words(title: &str, target: &str) -> String {
    let alt: String =
        title.chars().filter(|c| !matches!(c, '[' | ']' | '(' | ')' | '\n' | '\r')).collect();
    format!("![{}]({target})\n", if alt.trim().is_empty() { "a drawing" } else { alt.trim() })
}

/// POST `/api/identity/{root}/docs/{doc_id}/publish/drawing` - publish a drawing as a picture
/// (DRAWING.md). The body is the page's flattened picture of the drawing (webp or png); the node
/// launders it as it does every picture - decode, re-encode to AVIF - mints its public twin, and
/// publishes the drawing through the ordinary door with a Marquee body that is that picture, titled
/// as the drawing is. So the post is words-and-a-picture like any other, the drawing keeps
/// `published_as` as a draft does, a republish inside the day updates the same post, and
/// `DELETE /posts/{post}` takes it down.
///
/// One drawing at a time, with no taxonomy: a set of drawings published together is a later door.
///
/// The query carries what Writer's publish bar sends in its body (the bar is shared, doc/publishbar.js):
/// `settled`, `trusted_only` and `audience`, the wishes, and `tz_offset_min` for a claimed date. A claimed
/// date in the past dates the post, as Writer's does; a future one would be a schedule, and the
/// sweep that mints schedules publishes words, not drawings - so it is refused, in words. `as_group`
/// posts it in public as one of the poster's public groups, as the words' door does
/// (plans/PUBLIC_GROUPS.md): an open post, claimed on the poster's public lane once it's minted. After
/// posting, the drawing is stamped with the version it published (`published_head`), which is how
/// the bar knows a drawing has changed since.
#[derive(serde::Deserialize, Default)]
pub(crate) struct DrawingPublish {
    #[serde(default)]
    pub settled: bool,
    /// Sealed, when asked; unasked, the draft's own seal wish holds, as at the words' door.
    #[serde(default)]
    pub trusted_only: Option<bool>,
    /// Who it's for, as Writer's body names it: a contact tag, `@onward`, or empty for no list.
    #[serde(default)]
    pub audience: Option<String>,
    #[serde(default)]
    pub tz_offset_min: i32,
    /// In public, as this public group (plans/PUBLIC_GROUPS.md).
    #[serde(default)]
    pub as_group: Option<String>,
    /// The drawing, at a group's door (whose path names the group, not the draft).
    #[serde(default)]
    pub doc: Option<String>,
}

async fn publish_drawing_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    Query(req): Query<DrawingPublish>,
    picture: Bytes,
) -> Result<Json<PublishResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let to = crate::publication::To::of(None, req.as_group.as_deref())?;
    let posted =
        publish_drawing(&state, &session, &data, &root, &doc_id, &to, &req, picture).await?;
    Ok(Json(PublishResponse {
        post_id: Some(hex::encode(posted.post)),
        scheduled_for: None,
        published_ms: Some(posted.dated_ms.unwrap_or_else(crate::clock::now_ms)),
        dated_ms: posted.dated_ms,
        baking: None,
        date_kept: posted.date_kept,
    }))
}

/// A drawing, posted (`publish_drawing`).
pub(crate) struct DrawingPosted {
    pub post: [u8; 16],
    pub dated_ms: Option<i64>,
    pub date_kept: bool,
}

/// The drawing kind (plans/ONE_PUBLISH.md, slice 5), by either door - its own, or a group's. The
/// kind makes the body: the drawing's draft read (`drawing_draft`: its title, its version, its
/// date by the rulings every road shares) and the page's flattened picture laundered as every
/// picture is. The destination mints it:
///
/// - **in public**, or as a public group: the picture as a public twin - sealed under the post's
///   own key when the post is, or the post would ship a public copy of the very picture it seals -
///   and the post as words that embed it, then what every public mint owes (`after_public`);
/// - **into a group**: the picture as the group's media document, the post on the poster's lane
///   (`roster::post_picture`).
///
/// Either way the drawing is stamped with the version it published (`published_head`), which is
/// how the bar knows it has changed since.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn publish_drawing(
    state: &AppState,
    session: &Session,
    data: &store::Store,
    root: &str,
    doc_id: &[u8; 16],
    to: &crate::publication::To,
    req: &DrawingPublish,
    picture: Bytes,
) -> Result<DrawingPosted, AppError> {
    use crate::record::documents::Format;
    let docs = data.documents();
    let live = crate::publication::live(state, data, root, doc_id, to).await?;
    let DrawingDraft { title, head, dated_ms, date_kept } =
        drawing_draft(session, data, doc_id, req.tz_offset_min, live).await?;
    let post = match to {
        crate::publication::To::Group(group) => {
            crate::publication::admit(state, root, to).await?;
            let ingested = launder_drawing(picture).await?;
            let wishes =
                crate::roster::Wishes { dated_ms, settled: req.settled, ..Default::default() };
            crate::roster::post_picture(state, data, root, group, doc_id, &title, ingested, wishes)
                .await?
        }
        crate::publication::To::Public | crate::publication::To::AsGroup(_) => {
            let seal = public_seal(data, doc_id, req.trusted_only, req.audience.as_deref()).await?;
            let post_key = docs.post_key_if(doc_id, seal.trusted_only).await?;
            let onward = post_key.is_some() && seal.onward;
            // As the group: an open post by a member, judged before anything is minted.
            let asked =
                crate::publication::Asked { sealed: post_key.is_some(), ..Default::default() };
            crate::publication::refuse(to, asked)?;
            crate::publication::admit(state, root, to).await?;
            let ingested = launder_drawing(picture).await?;
            let db = state.user_dbs.held(root).await.map_err(AppError::Internal)?;
            let signer =
                super::load_signing_key(&state.node_db, &state.keystore, &session.account.id, root)
                    .await?;
            // Held still while the twin, the post and its labels land - one fold for the lot.
            let held = crate::fold::hold(root);
            let twin = crate::record::documents::save_public_media(
                &db,
                &signer,
                &state.files,
                &title,
                ingested,
                post_key,
                None,
                false,
            )
            .await?;
            let target = crate::record::bake::public_media_target(root, &twin, Format::Avif, false);
            let flags = crate::record::documents::PublishFlags {
                settled: req.settled,
                trusted_only: post_key.is_some(),
                dated_ms,
                part_of: None,
                seal_of: None,
                onward,
                room: false,
                im: false,
                mixtape: false,
            };
            let post = docs
                .publish(doc_id, Some(drawing_words(&title, &target)), vec![twin], None, flags)
                .await?;
            crate::publication::after_public(state, data, root, doc_id, post, None, flags, to)
                .await?;
            drop(held);
            crate::fold::fold_now(state, root).await;
            post
        }
    };
    if let Some(head) = head {
        data.annotations().set_field(doc_id, store::PUBLISHED_HEAD, &head).await?;
    }
    Ok(DrawingPosted { post, dated_ms, date_kept })
}

/// A public post's seal, as the draft and the request say (PROJECT_PLAN's Post visibility and
/// Contact tags) - read alike by the publish door and the publish-due sweep (scheduled.rs).
pub(crate) struct PublicSeal {
    pub trusted_only: bool,
    pub audience: Option<String>,
    /// "People I trust, and onward" (Contact tags, ruling 7): the audience says so, and the header
    /// carries it so every node's share door and key lane know.
    pub onward: bool,
}

/// The seal for `doc_id`: `wish` is the request's trusted-only word, if it said one, and `asked`
/// its audience. The draft's seal wish (a copy of a sealed post, PROJECT_PLAN's Copying a post)
/// holds when the request names no wish of its own; a named wish, either way, is the word. An
/// audience is a seal.
pub(crate) async fn public_seal(
    data: &store::Store,
    doc_id: &[u8; 16],
    wish: Option<bool>,
    asked: Option<&str>,
) -> Result<PublicSeal, AppError> {
    let audience = draft_audience(data, doc_id, asked).await?;
    let trusted_only = match wish {
        Some(w) => w,
        None => data
            .annotations()
            .field(doc_id, store::SEAL_WISH)
            .await?
            .is_some_and(|v| v.trim() == "yes"),
    } || audience.is_some();
    let onward = trusted_only && audience.as_deref() == Some(crate::postkeys::ONWARD_AUDIENCE);
    Ok(PublicSeal { trusted_only, audience, onward })
}

/// The audience a publish seals its post for (Contact tags, ruling 4): `asked` on this publish,
/// or standing on the draft from the last one - an audience rides the draft, and an empty one asked
/// for clears it. An audience is a sealed post by definition. Shared by the words' door and the
/// drawing's.
async fn draft_audience(
    data: &store::Store,
    doc_id: &[u8; 16],
    asked: Option<&str>,
) -> Result<Option<String>, AppError> {
    if let Some(a) = asked {
        let a = a.trim().to_lowercase();
        data.annotations().set_field(doc_id, store::AUDIENCE, &a).await?;
    }
    let audience =
        data.annotations().field(doc_id, store::AUDIENCE).await?.filter(|a| !a.trim().is_empty());
    // "Only show to the people mentioned" (Contact tags, ruling 5) needs somebody mentioned:
    // a room with nobody in it is a mistake, not a post.
    if audience.as_deref() == Some(crate::postkeys::MENTIONED_AUDIENCE)
        && draft_mentions(data, doc_id).await?.is_empty()
    {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.mention-someone-first",
            "mention someone first, because a post for the people mentioned needs a user card in the words"
        )));
    }
    Ok(audience)
}

async fn publish_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    body: Option<Json<PublishRequest>>,
) -> Result<Response, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    // A publish already under way for this note (crate::publishing): this POST is the poll.
    let data = store::open(&state, &session.account.id, &root).await?;
    if let Some(answer) = crate::publishing::ask(&root, &doc_id) {
        return answer;
    }
    // Before the mint: publishing restates the draft's tags, this one among them (made_with.rs).
    crate::made_with::mark(&session, &data, &doc_id).await?;
    let req = body.map(|Json(b)| b);
    let reply = match req.as_ref().and_then(|b| b.reply_to.as_ref()) {
        Some(parent) => Some(resolve_reply_link(&state, parent).await?),
        None => None,
    };
    let settled = req.as_ref().and_then(|b| b.settled).unwrap_or(false);
    let PublicSeal { trusted_only, audience, onward } = public_seal(
        &data,
        &doc_id,
        req.as_ref().and_then(|b| b.trusted_only),
        req.as_ref().and_then(|b| b.audience.as_deref()),
    )
    .await?;
    // A reply to a sealed parent is sealed under the PARENT's key (PROJECT_PLAN's Replies
    // under the author's seal): the key comes from the memo - a replier who never could
    // read the parent has none, and is refused with words - and rides the draft as its
    // trusted key, so the mint seals the words under it and every door judges the reply by
    // the parent's author. The seal is not the commenter's to choose. Media in such a
    // reply is refused for now: a twin's key is looked up by the twin's own id, and a twin
    // cannot name the parent whose key it would need (a residual).
    let parent_sealed = match &reply {
        Some((parent, _)) => sealed_parent_key(&state, parent, &root).await?,
        None => None,
    };
    if let Some(key) = parent_sealed {
        data.annotations().set_field(&doc_id, store::TRUSTED_KEY, &hex::encode(key)).await?;
    }
    let trusted_only = trusted_only || parent_sealed.is_some();
    // Whose seal the reply wears, stated on its header and on every twin it bakes
    // (PROJECT_PLAN's Replies under the author's seal): the parent post, so a door judging
    // the reply - or a picture inside it, which cannot name the post that embeds it - asks
    // the parent author's trust and looks for the parent's key.
    let seal_of = parent_sealed.and(reply.map(|(parent, _)| parent));
    // The preferred date (PUBLISH.md), as every road reads it (crate::publication).
    let tz_offset_min = req.as_ref().and_then(|b| b.tz_offset_min).unwrap_or(0);
    let dated_ms = crate::publication::claimed(&data, &doc_id, tz_offset_min).await?;
    // Publication goes through the media pre-pass (record::bake): embedded private media
    // bakes inline; external media bakes in the background, and until it lands the answer
    // is 202 with the modal's item list - re-POST to check again (idempotent).
    let room = req.as_ref().and_then(|b| b.room).unwrap_or(false);
    if room && reply.is_some() {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-room-is-not-a-reply",
            "a room is a post of its own, not a reply"
        )));
    }
    // An IM (CHAT.md, ruling 12): a room sealed to exactly ONE other person. The door
    // checks the shape rather than trusting the word - the whole of ruling 12 (nobody
    // mutes, closes, deletes or passes it along; both sides keep it whole) rests on the
    // pair being a pair, and the pair is the author plus the one person the seal admits.
    let im = req.as_ref().and_then(|b| b.im).unwrap_or(false);
    if im {
        let named: Vec<String> = draft_mentions(&data, &doc_id)
            .await?
            .into_iter()
            .map(hex::encode)
            .filter(|m| m != &root)
            .collect();
        if !room
            || audience.as_deref() != Some(crate::postkeys::MENTIONED_AUDIENCE)
            || named.len() != 1
        {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.an-im-is-a-room-for-two",
                "a private chat is a room for two, which is sealed to one other person and nobody else"
            )));
        }
    }
    // Closing an IM is not a thing anyone may do (ruling 12): between two people the
    // honest powers are to stop talking and to block, and both are one person's own.
    if settled && already_im(&state, &data, &root, &doc_id).await? {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-private-chat-doesnt-close",
            "a private chat can't be closed, so stop talking or block them"
        )));
    }
    // Where it goes (crate::publication): in public, or in public as a public group the poster
    // is in - an open post, as the one table says. A schedule carries it (Curtis, 2026-10-18):
    // the plan names the group, and the sweep asks again on the day and claims what it mints.
    let to = crate::publication::To::of(None, req.as_ref().and_then(|b| b.as_group.as_deref()))?;
    let asked = crate::publication::Asked { sealed: trusted_only, room, im, book: false };
    crate::publication::refuse(&to, asked)?;
    crate::publication::admit(&state, &root, &to).await?;
    // What the date makes of it, by the rulings every road shares (crate::publication): now, or
    // a schedule - nothing touches the public chain until the day, the plan on the draft's
    // private meta naming this device's leaf as the one that mints - or a refusal.
    let shape = crate::publication::Shape {
        answers: reply.is_some(),
        room: room || im,
        live: crate::publication::live(&state, &data, &root, &doc_id, &to).await?,
    };
    let (dated_ms, date_kept) =
        match crate::publication::when(dated_ms, shape, crate::clock::now_ms())? {
            crate::publication::When::Now { dated_ms, kept } => (dated_ms, kept),
            crate::publication::When::Later(at) => {
                let plan = crate::publication::Plan {
                    at,
                    by: data.leaf_hex(),
                    settled,
                    trusted_only,
                    group: None,
                    as_group: to.group().map(hex::encode),
                };
                crate::publication::schedule(&data, &doc_id, &plan).await?;
                return Ok(Json(PublishResponse {
                    post_id: None,
                    scheduled_for: Some(at),
                    published_ms: None,
                    dated_ms: None,
                    baking: None,
                    date_kept: false,
                })
                .into_response());
            }
        };
    let flags = crate::record::documents::PublishFlags {
        settled,
        trusted_only,
        dated_ms,
        part_of: None,
        seal_of,
        onward,
        room,
        im,
        // A mixtape's draft is known for one (amp.rs `is_tape_draft`), so every road that publishes it -
        // this one, the schedule's sweep - mints a mixtape without being told.
        mixtape: crate::amp::is_tape_draft(&data, &doc_id).await?,
    };
    // The publication itself runs as a job (crate::publishing): a post with many pictures can
    // outlast what a proxy will hold a request open for, so past a few seconds this answers
    // 202 with each picture's standing and the job carries on; the client's re-POST polls it.
    drop(data);
    let (job_state, account, job_root) = (state.clone(), session.account.id, root.clone());
    crate::publishing::run(&root, &doc_id, move |progress| async move {
        let (state, root) = (job_state, job_root);
        // Each step's time, at debug beside the fold's own "fold legs" (2026-10-02: a small edit
        // took 30-40 s, and nothing said which step held it).
        let t0 = std::time::Instant::now();
        let data = store::open(&state, &account, &root).await?;
        // The fold lane holds still while the publish writes (fold::hold): every twin, the post and
        // its labels land first, and the drain below folds them as one run instead of one each.
        let held = crate::fold::hold(&root);
        let t_open = t0.elapsed();
        let t = std::time::Instant::now();
        match crate::record::bake::publish_reporting(
            &state,
            &data,
            &root,
            &doc_id,
            reply,
            flags,
            Some(&progress),
        )
        .await?
        {
            crate::record::bake::Outcome::Posted(post_id) => {
                let t_mint = t.elapsed();
                let t = std::time::Instant::now();
                crate::publication::after_public(
                    &state, &data, &root, &doc_id, post_id, reply, flags, &to,
                )
                .await?;
                let t_after = t.elapsed();
                drop(held); // before the drain: under its own hold it would fold the burst half-written
                            // The 200 means the post's labels SHOW (2026-09-07: a republish that dropped a
                            // user card still listed the mention on the very next read): the restated
                            // statements reach the memo through the fold lane, which nothing else rings
                            // for this append. Drain it here - the label doors' read-your-writes idiom.
                            // The sweeps that also mint (books, schedules) answer nobody and leave it to
                            // the beat.
                let t = std::time::Instant::now();
                crate::fold::fold_now(&state, &root).await;
                tracing::debug!(
                    root = %root,
                    total_ms = t0.elapsed().as_millis() as u64,
                    open_ms = t_open.as_millis() as u64,
                    mint_ms = t_mint.as_millis() as u64,
                    after_ms = t_after.as_millis() as u64,
                    fold_ms = t.elapsed().as_millis() as u64,
                    "publish job steps"
                );
                Ok(Json(PublishResponse {
                    post_id: Some(hex::encode(post_id)),
                    scheduled_for: None,
                    published_ms: Some(flags.dated_ms.unwrap_or_else(crate::clock::now_ms)),
                    dated_ms: flags.dated_ms,
                    baking: None,
                    date_kept,
                })
                .into_response())
            }
            crate::record::bake::Outcome::Baking(items) => Ok((
                axum::http::StatusCode::ACCEPTED,
                Json(PublishResponse {
                    post_id: None,
                    scheduled_for: None,
                    published_ms: None,
                    dated_ms: None,
                    baking: Some(items),
                    date_kept,
                }),
            )
                .into_response()),
        }
    })
    .await
}

/// GET `/api/identity/{root}/posts/{post_id}/replies` - the AUTHOR's view of their own
/// post's thread index (PROJECT_PLAN's Replies slice 6): every reply this node knows, including the
/// strangers' held for the nod, each row carrying `served` - the curation bit as it stands.
/// The public read (idface) shows only what `served` is true of; this surface exists so the
/// author can see what is waiting and nod it in (a `comments` register PUT, which drains
/// the fold so the door speaks the new bit on the next ask).
async fn own_post_replies_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, post_id)): Path<(String, String)>,
    axum::extract::Query(q): axum::extract::Query<OwnRepliesQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _owned = store::open(&state, &session.account.id, &root).await?;
    if hex::decode(&post_id).map(|b| b.len()) != Ok(16) {
        return Err(AppError::BadRequest(crate::msg!(
            "roster.not-a-document-id",
            "that isn't a document id"
        )));
    }
    let after = match (q.after_ms, q.after_doc) {
        (Some(ms), Some(d)) => Some((ms, d)),
        _ => None,
    };
    let (replies, more) = crate::replies::replies_of(&state.node_db, &root, &post_id, after, None)
        .await
        .map_err(AppError::Internal)?;
    let mut rows = Vec::with_capacity(replies.len());
    for r in replies {
        let served = crate::replies::servable(&state, &root, &r.author, &r.doc_id).await;
        let verdict =
            crate::replies::curation_verdict(&state.node_db, &root, &r.author, &r.doc_id).await;
        rows.push(serde_json::json!({
            "author": r.author,
            "doc_id": r.doc_id,
            "claimed_ms": r.claimed_ms,
            "served": served,
            "verdict": verdict,
        }));
    }
    let mode = crate::replies::curation_mode(&state.node_db, &root).await;
    Ok(Json(serde_json::json!({ "replies": rows, "more": more, "mode": mode })))
}

#[derive(Deserialize)]
struct OwnRepliesQuery {
    after_ms: Option<i64>,
    after_doc: Option<String>,
}

/// DELETE `/api/identity/{root}/posts/{post_id}` - take a published post back off the network.
///
/// **The public counterpart to deleting a note, and deliberately its own gesture.** A note and
/// its post are two documents (Copy, Don't Flip): publishing mints the post beside the note
/// rather than flipping the note public, so removing one has no business removing the other.
/// Deleting your draft is housekeeping in your own drawer and leaves the post standing; this is
/// the act that changes what other people can see, and it takes the PUBLIC document's id because
/// that is the thing it destroys.
///
/// What it mints is a content-free tombstone on the posts chain, which travels wherever the post
/// travelled: off the author's shelf, out of every follower's journal on the next public move,
/// and - for anyone holding only a fragment - `Gone` on their next revalidation, all the way
/// down the share tree.
///
/// Idempotent: retracting an already-retracted post writes another tombstone saying the same
/// thing, and the fold is LWW.
async fn unpublish_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, post_id)): Path<(String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let post_id = hex_fixed::<16>(&post_id, "post id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    if !data.documents().is_public(&post_id).await? {
        return Err(AppError::NotFound(crate::msg!(
            "identity.routes.that-post-isnt-on-your-shelf",
            "that post isn't on your public shelf. It may already be taken down"
        )));
    }
    // A private chat is nobody's to take down (CHAT.md, ruling 12): the record is two
    // people's, not the one who happened to open the window, and deleting the post would
    // orphan the other person's words. Blocking is the door out.
    if held_public_header(&state, &root, &hex::encode(post_id)).await?.is_some_and(|h| h.im) {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-private-chat-doesnt-delete",
            "a private chat can't be deleted because it belongs to both of you"
        )));
    }
    // The pin lives and dies with the comment (PROJECT_PLAN's Replies): read the post's own thread
    // links BEFORE the tombstone lands, so a deleted reply retracts the pointers it
    // minted. Retraction is the silent pointer write, exactly like un-sharing by hand -
    // and it IS un-sharing: one pointer per (author, doc), so a manual share of the same
    // parent goes with it, a named consequence of "a reply is a recommendation".
    let reply_pins = crate::record::documents::public_doc(data.db(), &post_id)
        .await?
        .map(|p| (p.reply_to, p.thread_root));
    let signed = data.documents().retract_post(&post_id).await?;
    // A post some public group counted as its own is the group's no longer (plans/PUBLIC_GROUPS.md).
    crate::roster::unclaim_public(&state, &data, &root, &post_id).await?;
    if let Some((reply_to, thread_root)) = reply_pins {
        let mut pins: Vec<(String, String)> = Vec::new();
        pins.extend(reply_to);
        pins.extend(thread_root);
        pins.dedup();
        for (author_hex, doc_hex) in pins {
            let (Some(author), Ok(doc)) = (
                crate::pubkey::decode(&author_hex),
                hex::decode(&doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice())),
            ) else {
                continue;
            };
            let Ok(doc) = doc else { continue };
            if author_hex == root {
                continue; // your own posts were never pinned
            }
            if let Err(e) = data.rebroadcasts().share(&author, &doc, None).await {
                tracing::debug!(author = %author_hex, error = ?e,
                    "a deleted reply's pin retraction failed; un-share by hand");
            }
        }
    }
    // Release the note that claimed this post. A tombstone is final for the POST's id, and the
    // recourse for a typo is delete-and-repost under a new one - but `publish` reuses whatever
    // id `published_as` names, so leaving the annotation standing made the canonical recourse
    // impossible: the draft went on reading "posted", stayed sealed, and re-posting it minted
    // versions into the buried id - a 200 that nobody would ever see (found 2026-08-13 by
    // reading, confirmed the day the take-it-down button became reachable). Cleared, the note
    // is honestly a draft again and the next publish mints the fresh id finality requires.
    if let Some(note) = data.annotations().note_claiming(&post_id).await? {
        data.annotations().clear_field(&note, crate::record::store::PUBLISHED_AS).await?;
    }
    // The public lane moved: `retract_vanished` reconciles every reader's journal against the
    // shelf this post has just left, and every fragment holder hears `Gone` when they next ask.
    // Through the fold lane, DRAINED: the person who pressed "take it down" reads their own
    // feed next, and the 200 must mean the journal sweep already ran.
    let generation = crate::fold::nudge(&state, &root);
    crate::fold::drain(&root, generation).await;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(serde::Deserialize)]
struct RebroadcastRequest {
    /// Root pubkey of the document's author, hex. Never the sharer - that is `{root}`.
    author: String,
    /// Which document of theirs, hex (16 bytes).
    doc_id: String,
    /// The version being endorsed, hex (32 bytes). Omit and this node resolves what it
    /// currently holds - which is the honest answer to "what did the sharer see", since the
    /// bytes they read were served from exactly that head. A client passing a hash it read on
    /// an earlier page load would be endorsing something staler than what it showed.
    #[serde(default)]
    version: Option<String>,
    /// Withdraw the share instead of making one. An explicit word rather than "no version",
    /// because absence now means "resolve it for me" and one field cannot mean both.
    #[serde(default)]
    retract: bool,
}

#[derive(serde::Serialize)]
struct RebroadcastItem {
    author: String,
    doc_id: String,
    /// Absent on a withdrawn share, which is why the list can be read as "what I share now".
    #[serde(skip_serializing_if = "Option::is_none")]
    version_seen: Option<String>,
    shared_at_ms: i64,
}

/// May `root` share someone else's post: the refusals every share passes, by the share button
/// (`rebroadcast_handler`) or by the pin a reply mints (`share_one`). Found 2026-12-17
/// (plans/POLISH_AUDIT.md, item 12): the reply pin was a copy of the button's door that had
/// drifted without both refusals, so a reply to a sealed post put a pointer to it on the replier's
/// public chain, and a reply to a group's post aimed the world at it.
///
/// Out of a group, no (plans/GROUPS.md, section 7): the author chose the group for its audience,
/// and a pointer would aim the world at what only the group's door serves.
///
/// A sealed post is not passed along (Curtis, 2026-09-08): a share moves the pointer and the
/// carriage, never the key, so it means less than a share usually does - "it won't work the way
/// users expect it to". (The settled wish used to refuse here too; since 2026-09-10 it means
/// comments off and nothing else - "no rebroadcast" on an open post was a request any relay could
/// ignore, and on a sealed one the seal already holds.) Except "people I trust, and onward"
/// (Contact tags, ruling 7): the author asked for the hop, so the share stands - by someone who
/// can read the words, since their node will be handing the key to the people they trust. The
/// grant notes them as a holder here, which is what the key lane's onward hop walks.
async fn may_share(
    state: &AppState,
    root: &str,
    author: &[u8; 32],
    doc_id: &[u8; 16],
) -> Result<(), AppError> {
    let author_hex = hex::encode(author);
    let doc_hex = hex::encode(doc_id);
    if crate::fanout::in_a_group(&state.node_db, root, &author_hex, &doc_hex)
        .await
        .map_err(AppError::Internal)?
    {
        return Err(AppError::BadRequest(crate::msg!(
            "roster.group-posts-stay",
            "a group's post stays in its group"
        )));
    }
    if let Some(h) = held_public_header(state, &author_hex, &doc_hex).await? {
        if h.trusted_only && !h.onward {
            return Err(AppError::BadRequest(crate::msg!(
                "roster.sealed-stays",
                "a post shared only with people the author trusts is not passed along"
            )));
        }
        if h.trusted_only {
            if crate::idface::key_for(state, &author_hex, doc_id, root, None).await.is_none() {
                return Err(AppError::BadRequest(crate::msg!(
                    "identity.routes.onward-needs-the-key",
                    "you can only pass along words you can read"
                )));
            }
            crate::postkeys::grant(&state.node_db, &author_hex, &doc_hex, root)
                .await
                .map_err(AppError::Internal)?;
        }
    }
    Ok(())
}

/// One share, end to end: resolve the held version, append the pointer, tell the author,
/// journal to the sharer's rebroadcast-followers, knock eagerly. The rebroadcast POST's
/// core and the reply pin's (PROJECT_PLAN's Replies: a reply IS a recommendation, so a pin is this
/// exact act - one pointer kind, one semantics).
async fn share_one(
    state: &AppState,
    data: &store::Store,
    root: &str,
    author: [u8; 32],
    doc_id: [u8; 16],
    announce: bool,
) -> Result<(), AppError> {
    may_share(state, root, &author, &doc_id).await?;
    let version =
        crate::fragments::current_version(state, &author, &doc_id).await.ok_or_else(|| {
            AppError::BadRequest(crate::msg!(
                "roster.share-unread",
                "this computer doesn't have that post yet, so it can't share what it hasn't read"
            ))
        })?;
    let entry = data.rebroadcasts().share(&author, &doc_id, Some(version)).await?;
    let author_hex = hex::encode(author);
    // `announce: false` is the reply's PARENT pin (PROJECT_PLAN's Replies slice 4): the COMMENT notice
    // minted beside it says everything "shared your post" would and more, so the murmur
    // stays unminted rather than arriving as the same act said twice. The share itself is
    // identical either way - only the envelope differs.
    if announce {
        match data
            .notices()
            .seal(
                &author,
                &entry,
                ringtome_proto::deliver::notice_kind::REBROADCAST,
                state.config.pow_requested_bits,
            )
            .await
        {
            Ok(envelope) => {
                if let Err(e) =
                    crate::outbox::queue(&state.node_db, root, &author_hex, &envelope).await
                {
                    tracing::warn!(author = %author_hex, error = ?e, "could not queue a share notice");
                }
            }
            Err(e) => {
                tracing::warn!(author = %author_hex, error = ?e, "could not seal a share notice")
            }
        }
    }
    crate::fanout::backfill_share(state, root, &author_hex, &doc_id).await;
    // Knock NOW rather than at the next backstop beat (the eager-knock idiom). Spawned:
    // the sharer should not wait on a stranger's node to answer.
    let eager = state.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::outbox::sweep(eager).await {
            tracing::debug!(error = ?e, "eager share-notice delivery failed");
        }
    });
    Ok(())
}

/// POST `/api/identity/{root}/rebroadcasts` - share one of someone else's documents, or
/// withdraw a share with `retract`.
///
/// The pointer is all this handler writes, and that has stopped meaning what it used to. The
/// **pin** - the obligation to keep a fresh copy of what the pointer points at - is not written
/// here but folded out of the chain by `rebroadcast::refresh_from` (hosted-only, on the frontier
/// move this append causes), and the copy is already in hand: resolving `version` below reads
/// `fragments`, so the ordinary path can only share a document this node already holds and can
/// already serve on the fragment ALPN. A reader no longer needs the author's chain to resolve a
/// share, which is the whole of *Pointer Plus Pinned Replica* and the reason a fourth hop exists.
async fn rebroadcast_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<RebroadcastRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let author = hex_fixed::<32>(&req.author, "author root")?;
    let doc_id = hex_fixed::<16>(&req.doc_id, "doc id")?;
    if author == hex_fixed::<32>(&root, "root")? {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.rebroadcast-is-for-other-peoples-documents",
            "a persona rebroadcasts other people's documents; publish your own"
        )));
    }
    let data = store::open(&state, &session.account.id, &root).await?;
    // The buttons aren't on a group's post or a sealed one; the door refuses what no button
    // reaches.
    if !req.retract {
        may_share(&state, &root, &author, &doc_id).await?;
    }
    let version = if req.retract {
        None
    } else {
        match req.version.as_deref() {
            Some(v) => Some(hex_fixed::<32>(v, "version hash")?),
            None => {
                Some(crate::fragments::current_version(&state, &author, &doc_id).await.ok_or_else(
                    || {
                        AppError::BadRequest(crate::msg!(
                    "roster.share-unread",
                    "this computer doesn't have that post yet, so it can't share what it hasn't read"
                ))
                    },
                )?)
            }
        }
    };
    let entry = data.rebroadcasts().share(&author, &doc_id, version).await?;

    // Tell the author, if there is anything to tell. A withdrawal is deliberately silent -
    // "I stopped sharing your post" is an absence, and `verify_claim` refuses to carry it.
    //
    // Queued ALWAYS when it is a real share, exactly as the follow notice is: whether the
    // author already syncs us is a fact only their node holds, and their gate discards a
    // redundant notice and answers "accepted". A sender that guesses here either misses people
    // silently or interrogates strangers about their follow lists.
    if version.is_some() {
        let author_hex = hex::encode(author);
        match data
            .notices()
            .seal(
                &author,
                &entry,
                ringtome_proto::deliver::notice_kind::REBROADCAST,
                state.config.pow_requested_bits,
            )
            .await
        {
            Ok(envelope) => {
                if let Err(e) =
                    crate::outbox::queue(&state.node_db, &root, &author_hex, &envelope).await
                {
                    tracing::warn!(author = %author_hex, error = ?e, "could not queue a share notice");
                }
            }
            Err(e) => {
                tracing::warn!(author = %author_hex, error = ?e, "could not seal a share notice")
            }
        }
    }

    // Journal it to the sharer's rebroadcast-followers now, rather than whenever the original
    // author next posts - the `backfill_follow` gesture, for shares.
    if version.is_some() {
        crate::fanout::backfill_share(&state, &root, &hex::encode(author), &doc_id).await;
        // And knock NOW rather than at the next backstop beat. The periodic outbox sweep shares
        // the body sweep's cadence - five minutes - which is the right number for "keep knocking
        // politely at machines that are mostly asleep" and the wrong one for "tell this person
        // their post was shared". The public-edge mint already does exactly this for the same
        // reason: the sweep exists for the doors that were shut, not as the normal path to an
        // open one. Spawned, because the sharer should not wait on a stranger's node to answer.
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = crate::outbox::sweep(state).await {
                tracing::debug!(error = ?e, "eager share-notice delivery failed");
            }
        });
    }

    Ok(Json(serde_json::json!({
        "entry_hash": hex::encode(entry.hash()),
        "retracted": version.is_none(),
    })))
}

/// GET `/api/identity/{root}/rebroadcasts` - what this persona currently shares.
///
/// Withdrawn pointers are filtered here rather than returned with a flag: the fold keeps them as
/// LWW tombstones because it must, and that is a storage concern no reader should inherit.
async fn rebroadcasts_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let items: Vec<RebroadcastItem> = data
        .rebroadcasts()
        .all()
        .await?
        .into_iter()
        .filter(|r| !r.is_retracted())
        .map(|r| RebroadcastItem {
            author: r.author_root,
            doc_id: hex::encode(r.doc_id),
            version_seen: r.version_seen.map(hex::encode),
            shared_at_ms: r.received_at_ms,
        })
        .collect();
    // And what it shares into its groups (plans/GROUPS.md, section 7), for the share button's
    // "rebroadcast to" list.
    let groups: Vec<serde_json::Value> = crate::roster::shares_by(&state, &root)
        .await
        .map_err(AppError::Internal)?
        .into_iter()
        .map(|(group, author, doc_id)| {
            serde_json::json!({ "group": group, "author": author, "doc_id": doc_id })
        })
        .collect();
    Ok(Json(serde_json::json!({ "items": items, "groups": groups })))
}

/// GET `/api/identity/{root}/public-annotations/{author}/{doc}` - this persona's PRESENT
/// public statements about one post (PROJECT_PLAN's Public annotations, slice 1): their own labels on their
/// own post, or what they say about somebody else's.
async fn public_annotations_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let target_doc = hex_fixed::<16>(&doc, "doc id")?;
    hex_fixed::<32>(&author, "author root")?;
    let items: Vec<serde_json::Value> = data
        .public_annotations()
        .of(&author, &target_doc)
        .await?
        .into_iter()
        .map(|r| serde_json::json!({ "key": r.key, "value": r.value, "said_ms": r.received_at_ms }))
        .collect();
    Ok(Json(serde_json::json!({ "items": items })))
}

#[derive(Deserialize)]
struct PublicAnnotationPut {
    key: String,
    value: String,
}

/// PUT - state `key = value` about the post. A tag is `key: "tag", value: "saucy"`; a
/// single-valued key is the key and its value.
async fn public_annotation_put_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
    Json(req): Json<PublicAnnotationPut>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let target_author = hex_fixed::<32>(&author, "author root")?;
    let target_doc = hex_fixed::<16>(&doc, "doc id")?;
    // A group post's tags ride its group's lane (plans/GROUPS.md, section 7): a public one would
    // name the post on this persona's public chain.
    if crate::roster::holds_group_post(&state, &author, &target_doc)
        .await
        .map_err(AppError::Internal)?
    {
        return Err(AppError::BadRequest(crate::msg!(
            "routes.a-group-posts-tags-stay-in-its-group",
            "that's a post in a group: tag it in its group, where only its members see the tag"
        )));
    }
    // A label on a sealed post seals under the post's key (ruling 7) - the labeller must
    // hold it, which is to say they must be able to read the words.
    let seal = crate::idface::seal_key_for(&state, &author, &target_doc, &root).await?;
    // The tag rules every reader keeps (annotations.rs `bounded`, Curtis, 2026-09-27), kept
    // at this door too, so this node never says what the readers will drop: no reaction to
    // your own post, and two tags to a person on anybody else's.
    if req.key.trim() == ringtome_proto::PublicAnnotation::TAG_KEY {
        let value = req.value.trim();
        if author == root && crate::annotations::is_emoji_tag(value) {
            return Err(AppError::BadRequest(crate::msg!(
                "routes.no-reacting-to-your-own-post",
                "a reaction is for somebody else's post"
            )));
        }
        if author != root {
            let post_key = seal.as_ref().map(|(_, k)| *k);
            let said: Vec<String> = data
                .public_annotations()
                .of(&author, &target_doc)
                .await?
                .into_iter()
                .filter(|r| r.present)
                .filter_map(|r| {
                    if r.key == crate::annotations::SEALED_KEY {
                        post_key
                            .and_then(|k| crate::annotations::open_statement(&r.value, &k))
                            .filter(|(k, _)| k == ringtome_proto::PublicAnnotation::TAG_KEY)
                            .map(|(_, v)| v)
                    } else {
                        (r.key == ringtome_proto::PublicAnnotation::TAG_KEY).then_some(r.value)
                    }
                })
                .collect();
            if !said.iter().any(|v| v == value)
                && said.len() >= crate::annotations::MAX_TAGS_PER_LABELLER
            {
                return Err(AppError::BadRequest(crate::msg!(
                    "routes.two-tags-to-a-person",
                    "you can put {cap} tags on somebody else's post, so take one back first",
                    cap = crate::annotations::MAX_TAGS_PER_LABELLER
                )));
            }
        }
    }
    let (key, value) = match seal {
        Some((_, post_key)) => (
            crate::annotations::SEALED_KEY.to_string(),
            crate::annotations::seal_statement(&post_key, req.key.trim(), req.value.trim())
                .map_err(AppError::Internal)?,
        ),
        None => (req.key.trim().to_string(), req.value.trim().to_string()),
    };
    let signed =
        data.public_annotations().say(&target_author, &target_doc, &key, &value, true).await?;
    // The 200 means the label SHOWS (Curtis, 2026-08-31: a tag on someone else's post
    // vanished on refresh): the memo every surface reads is fed by the fold lane, and
    // nothing rang it for this append - the memo waited for the frontier sweep. Drain it
    // here, the contact-dial's read-your-writes idiom.
    crate::fold::fold_now(&state, &root).await;
    // The tagged notice (PROJECT_PLAN's Public annotations, slice 4), to the post's author when that is
    // somebody else: the annotation entry itself is the evidence, and the recipient's gate
    // drops it when they already pull us (the derived fold speaks there). A murmur, so
    // best-effort beside the statement, and knocked eagerly like a share's.
    if author != root {
        match data
            .notices()
            .seal(
                &target_author,
                &signed,
                ringtome_proto::deliver::notice_kind::TAGGED,
                state.config.pow_requested_bits,
            )
            .await
        {
            Ok(envelope) => {
                if let Err(e) =
                    crate::outbox::queue(&state.node_db, &root, &author, &envelope).await
                {
                    tracing::warn!(author = %author, error = ?e, "could not queue a tagged notice");
                }
                let eager = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = crate::outbox::sweep(eager).await {
                        tracing::debug!(error = ?e, "eager tagged-notice delivery failed");
                    }
                });
            }
            Err(e) => {
                tracing::warn!(author = %author, error = ?e, "could not seal a tagged notice")
            }
        }
    }
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// GET - how this reader's node scores one post (PROJECT_PLAN's Scores and sort orders): every
/// reaction with who said it, the dial that weighed it and its weight, the interest factor, and
/// the score - the dossier's "popularity". Only ever for a persona this session owns: it is a
/// readout of that persona's trust and follow dials, and nobody else's business.
async fn popularity_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    hex_fixed::<32>(&author, "author root")?;
    hex_fixed::<16>(&doc, "doc id")?;
    let facts: crate::selectivity::Facts = data.contacts().await?.into_iter().collect();
    let pair = (author.clone(), doc.clone());
    let reckoning = crate::score::scores(&state, &root, &facts, std::slice::from_ref(&pair))
        .await
        .map_err(AppError::Internal)?
        .remove(&pair)
        .expect("a score for every post asked");
    let names = crate::profiles::bylines(
        &state.node_db,
        &reckoning.parts.iter().map(|p| p.annotator.clone()).collect::<Vec<_>>(),
    )
    .await
    .map_err(AppError::Internal)?;
    let mut out = serde_json::to_value(&reckoning).map_err(|e| AppError::Internal(e.into()))?;
    out["names"] = serde_json::json!(names
        .iter()
        .filter_map(|(root, b)| b.name.clone().map(|n| (root.clone(), n)))
        .collect::<std::collections::BTreeMap<_, _>>());
    Ok(Json(out))
}

/// Does this reader have a dial on this person - trust or interest, low or above, and not blocked?
fn dialled(facts: &crate::selectivity::Facts, root: &str) -> bool {
    let Some(f) = facts.get(root) else { return false };
    if f.get("blocked").map(String::as_str) == Some("yes") {
        return false;
    }
    let at = |k: &str| {
        crate::selectivity::band_ordinal(f.get(k).map(String::as_str)).is_some_and(|o| o >= 1)
    };
    at("trust") || at("interest")
}

/// GET - who follows this persona, as best this node can tell (2026-09-28, Curtis: "how many
/// users do I know (or think) are publicly subscribed to me"). Only ever the persona's own: three
/// numbers, each labelled for what it is -
/// - `follow_you`: public follows from every chain this node holds - exact for those chains,
///   since a follow withdrawn leaves them - and `you_know` of those people you have a dial on;
/// - `told_you`: others whose follow notice reached your inbox - a stranger's unfollow sends no
///   notice, so it only climbs, and the stranger tier forgets past its depth;
/// - `computers`: the nodes that fetched you in the last week, your own devices left out - private
///   followers' nodes among them, which is the only trace a private follow leaves.
async fn followers_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let facts: crate::selectivity::Facts = data.contacts().await?.into_iter().collect();
    let at_least_low = |band: &Option<String>| {
        crate::selectivity::band_ordinal(band.as_deref()).is_some_and(|o| o >= 1)
    };
    let exact: std::collections::HashSet<String> =
        crate::edgegraph::edges_naming(&state.node_db, &root)
            .await
            .map_err(AppError::Internal)?
            .into_iter()
            .filter(|(_, _, interest)| at_least_low(interest))
            .map(|(a, _, _)| a)
            .collect();
    let you_know = exact.iter().filter(|p| dialled(&facts, p)).count();
    let told_you: std::collections::HashSet<String> = data
        .inbox()
        .page(5000)
        .await?
        .into_iter()
        .filter(|n| {
            n.kind == crate::notifications::KIND_PUBLIC_EDGE
                && crate::selectivity::band_ordinal(n.interest.as_deref()).is_some_and(|o| o >= 1)
                && n.sender_root != root
                && !exact.contains(&n.sender_root)
        })
        .map(|n| n.sender_root)
        .collect();
    let devices: std::collections::HashSet<String> =
        crate::net::sync::peers_for(&state.node_db, &root)
            .await
            .map_err(AppError::Internal)?
            .into_iter()
            .collect();
    let computers = crate::net::demand::askers_of(&state.node_db, &root, 100_000)
        .await
        .map_err(AppError::Internal)?
        .into_iter()
        .filter(|a| !devices.contains(a))
        .count();
    Ok(Json(serde_json::json!({
        "follow_you": exact.len(),
        "you_know": you_know,
        "told_you": told_you.len(),
        "computers": computers,
    })))
}

/// GET - the sync ledger for this persona (plans/SYNC_STATUS.md, pieces 2 and 4): its exchanges
/// running now, each of its other computers - by its key, which the page names, with what the ledger
/// last saw of it - the bodies still to come, and the node's network work, in counts.
async fn sync_status_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    super::require_owned(&state.node_db, &session.account.id, &root).await?;
    let mut status = state.sync_ledger.status(&root);
    let known =
        crate::net::sync::peer_leaves(&state.node_db, &root).await.map_err(AppError::Internal)?;
    let ledger = status["computers"].as_object().cloned().unwrap_or_default();
    let computers: Vec<serde_json::Value> = known
        .into_iter()
        .map(|(endpoint, leaf, last_synced_ms)| {
            let mut row = ledger.get(&endpoint).cloned().unwrap_or_else(|| serde_json::json!({}));
            row["endpoint"] = serde_json::json!(endpoint);
            row["leaf"] = serde_json::json!(leaf);
            row["last_synced_ms"] = serde_json::json!(last_synced_ms);
            row
        })
        .collect();
    status["computers"] = serde_json::json!(computers);
    let bodies =
        crate::net::bodies::waiting(&state.node_db, &root).await.map_err(AppError::Internal)?;
    status["bodies_waiting"] = serde_json::json!(bodies.coming);
    status["bodies_lost"] = serde_json::json!(bodies.lost);
    status["face"] = serde_json::json!(state.sync_ledger.face(&root, bodies.coming));
    // A first sync's progress, when this node adopted the persona (the computers page's box).
    status["first"] = serde_json::json!(state.sync_ledger.first_sync(
        &root,
        bodies.coming,
        bodies.lost,
        state.behind.is_behind(&root),
    ));
    Ok(Json(status))
}

/// GET - what this computer holds of the persona (plans/SYNC_STATUS.md, piece 5, the This computer
/// tab): counts a person can read off two devices and compare, and the sync code, which says
/// whether the chains themselves agree - counts differ for innocent reasons (a body still on its
/// way, a view not yet caught up), the code says where to look.
async fn sync_held_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    use crate::record::documents::Format;
    let data = store::open(&state, &session.account.id, &root).await?;
    let db = data.db();
    let frontiers =
        crate::net::sync::local_frontiers(db, true).await.map_err(AppError::Internal)?;
    let (docs, _) = data.documents().summaries().await?;
    let (mut notes, mut drawings, mut files, mut books) = (0u64, 0u64, 0u64, 0u64);
    for d in &docs {
        match Format::from_wire(d.format) {
            Format::Plaintext | Format::Marquee => notes += 1,
            Format::Drawing => drawings += 1,
            Format::Avif | Format::Apng | Format::WebmAv1 | Format::OggOpus => files += 1,
            Format::Book => books += 1,
            _ => {}
        }
    }
    let public = crate::record::documents::public_doc_count(db).await?.max(0) as u64;
    let (replies, _) = crate::record::documents::public_replies_fingerprint(db).await?;
    let replies = replies.max(0) as u64;
    let shares = data.rebroadcasts().all().await?.iter().filter(|r| !r.is_retracted()).count();
    // Every room, not those among the newest 500 posts (POLISH_AUDIT item 13).
    let rooms = crate::record::documents::public_rooms(db).await?.len();
    let lines =
        crate::chat::lines_by(&state.node_db, &root).await.map_err(AppError::Internal)?.len();
    let contacts = data.contacts().await?;
    let dialled = |band: &str| {
        contacts
            .iter()
            .filter(|(_, f)| f.get(band).is_some_and(|v| !v.is_empty() && v != "none"))
            .count()
    };
    let followers = crate::edgegraph::edges_naming(&state.node_db, &root)
        .await
        .map_err(AppError::Internal)?
        .into_iter()
        .filter(|(who, _, interest)| {
            who != &root
                && crate::selectivity::band_ordinal(interest.as_deref()).is_some_and(|o| o >= 1)
        })
        .count();
    let unlocks = crate::bank::unlocks_owned(&data).await.map_err(AppError::Internal)?.len();
    let ledger = crate::bank::line_count(&data).await.map_err(AppError::Internal)?;
    let bodies =
        crate::net::bodies::waiting(&state.node_db, &root).await.map_err(AppError::Internal)?;
    Ok(Json(serde_json::json!({
        "sync_code": crate::syncstatus::sync_code(&frontiers),
        "chains": frontiers.len(),
        "entries": crate::record::imaol::entry_count(db).await?,
        "disk_bytes": state.user_dbs.disk_bytes(&root),
        "documents": { "notes": notes, "drawings": drawings, "files": files, "books": books },
        "bodies_waiting": bodies.coming,
        "bodies_lost": bodies.lost,
        "posts": { "published": public.saturating_sub(replies), "replies": replies, "shares": shares },
        "chat": { "rooms": rooms, "lines": lines },
        "people": { "following": dialled("interest"), "trusting": dialled("trust"), "followers": followers },
        "bank": { "unlocks": unlocks, "lines": ledger },
    })))
}

/// GET - the sync report (plans/SYNC_STATUS.md, piece 7), as plain text for a bug report: this
/// computer, whether its memo agrees with its entries, every chain it holds beside what each of its
/// other computers last claimed, and each one's last exchanges.
async fn sync_report_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Response, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let db = data.db();
    let frontiers =
        crate::net::sync::local_frontiers(db, true).await.map_err(AppError::Internal)?;
    let chains = crate::net::sync::chain_ranges(db)
        .await
        .map_err(AppError::Internal)?
        .into_iter()
        .map(|(author, svc, instance, _, head, _)| (author, svc, instance, head))
        .collect();
    let drift = crate::net::frontier::memo_drift(&state.node_db, db, &root)
        .await
        .map_err(AppError::Internal)?;
    let this = crate::syncstatus::ThisComputer {
        endpoint: state.endpoint.id().to_string(),
        version: state.config.app_version.clone(),
        sync_code: crate::syncstatus::sync_code(&frontiers),
        chains,
        drift,
    };
    let text = state.sync_ledger.report(&root, &this);
    Ok(([(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

/// POST - check this computer's records of the persona and mend them (piece 7): the memo the
/// sync claims are read from, rebuilt from the entries - what a restart does at database open,
/// without the restart. Answers how many chains it found out of step.
async fn sync_repair_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let db = data.db();
    let drift = crate::net::frontier::memo_drift(&state.node_db, db, &root)
        .await
        .map_err(AppError::Internal)?;
    if !drift.is_empty() {
        tracing::info!(root = %root, chains = drift.len(), "repairing the memo from the entries, as asked");
        crate::net::frontier::reconcile_rows(&state.node_db, db, &root)
            .await
            .map_err(AppError::Internal)?;
    }
    Ok(Json(serde_json::json!({ "differed": drift.len() })))
}

/// GET - the persona's own dials, person by person (2026-10-07, for MCP's `list_contacts`): who it
/// follows (`interest`) and trusts, and the nickname it gave them - its private chain's `contact:`
/// registers, which the app reads off the mirror's stream instead. Named, through the bylines this
/// node holds. Only people with a dial or a nickname set.
async fn contacts_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let contacts = data.contacts().await?;
    let set = |v: Option<&String>| v.filter(|v| !v.is_empty() && v.as_str() != "none").cloned();
    /// Who, and the persona's follow, trust and nickname for them.
    type Contact = (String, Option<String>, Option<String>, Option<String>);
    let rows: Vec<Contact> = contacts
        .into_iter()
        .map(|(who, facts)| {
            (who, set(facts.get("interest")), set(facts.get("trust")), set(facts.get("nickname")))
        })
        .filter(|(_, i, t, n)| i.is_some() || t.is_some() || n.is_some())
        .collect();
    let roots: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let names =
        crate::profiles::bylines(&state.node_db, &roots).await.map_err(AppError::Internal)?;
    let people: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(who, interest, trust, nickname)| {
            serde_json::json!({
                "name": names.get(&who).and_then(|b| b.name.clone()),
                "root": who,
                "interest": interest,
                "trust": trust,
                "nickname": nickname,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "people": people })))
}

/// GET - who publicly follows or trusts this persona, as far as this node knows (2026-10-07, for
/// MCP's `list_followers`): the public edges naming it in the edge graph - people whose chains this
/// node holds - each with the bands they published. `/followers` gives the counts; this, the
/// people.
async fn followers_list_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Only an owner may ask: the store's open is the ownership check.
    store::open(&state, &session.account.id, &root).await?;
    let at_least_low = |band: &Option<String>| {
        crate::selectivity::band_ordinal(band.as_deref()).is_some_and(|o| o >= 1)
    };
    let edges: Vec<(String, Option<String>, Option<String>)> =
        crate::edgegraph::edges_naming(&state.node_db, &root)
            .await
            .map_err(AppError::Internal)?
            .into_iter()
            .filter(|(who, trust, interest)| {
                who != &root && (at_least_low(trust) || at_least_low(interest))
            })
            .collect();
    let roots: Vec<String> = edges.iter().map(|e| e.0.clone()).collect();
    let names =
        crate::profiles::bylines(&state.node_db, &roots).await.map_err(AppError::Internal)?;
    let people: Vec<serde_json::Value> = edges
        .into_iter()
        .map(|(who, trust, interest)| {
            serde_json::json!({
                "name": names.get(&who).and_then(|b| b.name.clone()),
                "root": who,
                "interest": interest,
                "trust": trust,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "people": people })))
}

/// GET - who among the people this reader has a dial on publicly trusts or follows `subject`: the
/// profile's "trusted by ... / followed by ..." (2026-09-28). Names, not a score - a stranger's word,
/// however many there are, counts for nothing here. Trust is the weightier claim (Curtis): a person
/// who both trusts and follows is said once, under trust; `followed` is only those who follow
/// without trusting. Each the first six, the reader's own trust in them first, and how many.
async fn known_followers_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, subject)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    hex_fixed::<32>(&subject, "subject root")?;
    let facts: crate::selectivity::Facts = data.contacts().await?.into_iter().collect();
    let at_least_low = |band: &Option<String>| {
        crate::selectivity::band_ordinal(band.as_deref()).is_some_and(|o| o >= 1)
    };
    let my_trust = |p: &str| {
        crate::selectivity::band_ordinal(
            facts.get(p).and_then(|f| f.get("trust")).map(String::as_str),
        )
        .unwrap_or(0)
    };
    let (mut trusted, mut followed): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for (p, trust, interest) in crate::edgegraph::edges_naming(&state.node_db, &subject)
        .await
        .map_err(AppError::Internal)?
    {
        if p == root || !dialled(&facts, &p) {
            continue;
        }
        if at_least_low(&trust) {
            trusted.push(p);
        } else if at_least_low(&interest) {
            followed.push(p);
        }
    }
    let rank = |list: &mut Vec<String>| {
        list.sort_by(|a, b| my_trust(b).cmp(&my_trust(a)).then_with(|| a.cmp(b)))
    };
    rank(&mut trusted);
    rank(&mut followed);
    let group = |list: &[String]| serde_json::json!({ "people": list.iter().take(6).collect::<Vec<_>>(), "count": list.len() });
    Ok(Json(serde_json::json!({ "trusted": group(&trusted), "followed": group(&followed) })))
}

/// DELETE - retract one statement: restate it absent, so an older copy cannot win it back.
async fn public_annotation_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, author, doc, key, value)): Path<(String, String, String, String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    // The author's own made-with label on their own post: a person's to retract (made_with.rs).
    if author == root && key == ringtome_proto::PublicAnnotation::TAG_KEY {
        crate::made_with::refuse_by_key(&session, &value)?;
    }
    let data = store::open(&state, &session.account.id, &root).await?;
    let target_author = hex_fixed::<32>(&author, "author root")?;
    let target_doc = hex_fixed::<16>(&doc, "doc id")?;
    // A group post's tags ride its group's lane (plans/GROUPS.md, section 7): taking a public one back
    // would name the post on this persona's public chain.
    if crate::roster::holds_group_post(&state, &author, &target_doc)
        .await
        .map_err(AppError::Internal)?
    {
        return Err(AppError::BadRequest(crate::msg!(
            "routes.a-group-posts-tags-stay-in-its-group",
            "that's a post in a group: tag it in its group, where only its members see the tag"
        )));
    }
    // A sealed label is retracted by the ciphertext it was said as (ruling 7): find it by
    // opening what this persona said about the post.
    let (key, value) =
        match crate::idface::seal_key_for(&state, &author, &target_doc, &root).await? {
            Some((_, post_key)) => {
                let said = data.public_annotations().of(&author, &target_doc).await?;
                let sealed = said
                    .into_iter()
                    .filter(|r| r.key == crate::annotations::SEALED_KEY)
                    .find(|r| {
                        crate::annotations::open_statement(&r.value, &post_key)
                            .is_some_and(|(k, v)| k == key && v == value)
                    })
                    .map(|r| r.value);
                match sealed {
                    Some(sealed) => (crate::annotations::SEALED_KEY.to_string(), sealed),
                    None => (key, value),
                }
            }
            None => (key, value),
        };
    let signed =
        data.public_annotations().say(&target_author, &target_doc, &key, &value, false).await?;
    crate::fold::fold_now(&state, &root).await; // the retraction shows on the same 200
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Caps on what publish replicates (PROJECT_PLAN's Public annotations: "within reason" is counts and lengths,
/// never a category exclusion). Past the cap, the rest is skipped with a warning - the words
/// must not fail with a label.
const REPLICATED_TAGS_CAP: usize = 32;

/// Publish-time replication (PROJECT_PLAN's Public annotations, slice 1): every annotation the draft carries -
/// tags, every set field (description, the claimed date), and its buckets - restated as
/// public statements on this persona's chain, about the freshly minted post. Copy, don't
/// flip: the draft keeps its private facts. Best-effort beside the publish, like the pins.
///
/// A DIFF, not a dump (the publication suite's "says nothing new when nothing changed"
/// caught the first cut appending the whole set on every re-publish): only statements the
/// chain does not already make are minted, and statements the draft no longer carries are
/// retracted - so a re-publish with untouched labels grows the chain by nothing, and
/// removing a tag from the draft and posting again takes it back in public.
/// Returns the mention statements this pass minted fresh - `(mentioned root hex, the
/// signed statement)` - for the envelope road to announce; a re-publish that keeps its
/// cards mints none and rings nobody twice.
/// The roots a draft's user cards name (`bake::mentions`), for a post sealed to the people
/// mentioned (Contact tags, ruling 5). Marquee only: plain text has no cards.
async fn draft_mentions(
    data: &store::Store,
    draft_id: &[u8; 16],
) -> Result<Vec<[u8; 32]>, AppError> {
    let docs = data.documents();
    let Some(doc) = docs.one(draft_id).await? else { return Ok(Vec::new()) };
    let format = doc
        .display_head()
        .map(|h| crate::record::documents::Format::from_wire(h.header.format))
        .unwrap_or(crate::record::documents::Format::Plaintext);
    if format != crate::record::documents::Format::Marquee {
        return Ok(Vec::new());
    }
    Ok(match docs.resolved(&doc).await?.body {
        Some(body) => crate::record::bake::mentions(&body),
        None => Vec::new(),
    })
}

/// Say what `desired` says about `target` and retract what it no longer says - sealed under
/// `post_key` when the target is sealed (ruling 7), plain otherwise. The lane holds
/// ciphertexts with fresh nonces, so "already said" is judged on the OPENED statements, and
/// a post that changed its seal (an open edit of a sealed post, or the reverse) sheds every
/// statement of the other kind. Returns the freshly said `(key, value, entry)` triples.
pub(crate) async fn restate_labels(
    data: &store::Store,
    self_root: &[u8; 32],
    target: &[u8; 16],
    desired: &std::collections::BTreeSet<(String, String)>,
    post_key: Option<[u8; 32]>,
) -> Result<Vec<(String, String, ringtome_proto::SignedEntry)>, AppError> {
    use crate::annotations::{open_statement, seal_statement, SEALED_KEY};
    let self_hex = hex::encode(self_root);
    let mut plain: std::collections::BTreeSet<(String, String)> = Default::default();
    let mut opened: std::collections::BTreeMap<(String, String), String> = Default::default();
    let mut unopenable: Vec<String> = Vec::new();
    for r in data.public_annotations().of(&self_hex, target).await? {
        if r.key == SEALED_KEY {
            match post_key.and_then(|k| open_statement(&r.value, &k)) {
                Some(kv) => {
                    opened.insert(kv, r.value);
                }
                None => unopenable.push(r.value),
            }
        } else {
            plain.insert((r.key, r.value));
        }
    }
    let mut fresh = Vec::new();
    match post_key {
        Some(key) => {
            for (k, v) in desired {
                if opened.contains_key(&(k.clone(), v.clone())) {
                    continue;
                }
                let sealed = seal_statement(&key, k, v).map_err(AppError::Internal)?;
                let signed = data
                    .public_annotations()
                    .say(self_root, target, SEALED_KEY, &sealed, true)
                    .await?;
                fresh.push((k.clone(), v.clone(), signed));
            }
            for (kv, sealed) in &opened {
                if !desired.contains(kv) {
                    data.public_annotations()
                        .say(self_root, target, SEALED_KEY, sealed, false)
                        .await?;
                }
            }
            for (k, v) in &plain {
                data.public_annotations().say(self_root, target, k, v, false).await?;
            }
        }
        None => {
            for (k, v) in desired.difference(&plain) {
                let signed = data.public_annotations().say(self_root, target, k, v, true).await?;
                fresh.push((k.clone(), v.clone(), signed));
            }
            for (k, v) in plain.difference(desired) {
                data.public_annotations().say(self_root, target, k, v, false).await?;
            }
            for sealed in opened.values() {
                data.public_annotations().say(self_root, target, SEALED_KEY, sealed, false).await?;
            }
        }
    }
    for sealed in &unopenable {
        data.public_annotations().say(self_root, target, SEALED_KEY, sealed, false).await?;
    }
    Ok(fresh)
}

/// A post's web address (plans/WEB_ADDRESSES.md): the path it was given at first publish, kept
/// (ruling 2: only a person changes it), else one made now from its title, or its date and first
/// words, under the folder of the notebook it came from - and, for a book's page, the book's
/// sections (ruling 6) - unique among the author's posts by the post's own id (webpath.rs).
async fn post_path(
    data: &store::Store,
    self_root: &[u8; 32],
    draft_id: &[u8; 16],
    post_id: &[u8; 16],
    in_book: bool,
    date_ms: i64,
    notebooks: &[String],
) -> Result<String, AppError> {
    let self_hex = hex::encode(self_root);
    if let Some(had) = data
        .public_annotations()
        .of(&self_hex, post_id)
        .await?
        .into_iter()
        .find(|r| r.key == crate::webpath::PATH_KEY)
    {
        return Ok(had.value);
    }
    let title = crate::record::documents::public_head(data.db(), post_id)
        .await?
        .map(|h| h.title)
        .unwrap_or_default();
    let words = if crate::webpath::slug(&title).is_empty() {
        let docs = data.documents();
        match docs.one(draft_id).await? {
            Some(doc) => match docs.resolved(&doc).await?.body {
                Some(body) => {
                    crate::record::bake::plain_words(&body, &|_| "(media)".into()).unwrap_or(body)
                }
                None => String::new(),
            },
            None => String::new(),
        }
    } else {
        String::new()
    };
    let leaf = crate::webpath::leaf(&title, &words, date_ms, post_id);
    let mut names: Vec<&String> = notebooks.iter().collect();
    names.sort();
    let mut folders: Vec<String> = Vec::new();
    if let Some(notebook) = names.into_iter().find(|n| crate::webpath::folder(n).is_some()) {
        folders.push(notebook.clone());
        if in_book {
            folders.extend(
                crate::webpath::sections_of(data, notebook, draft_id)
                    .await
                    .map_err(AppError::Internal)?,
            );
        }
    }
    let db = data.db();
    crate::webpath::unique(&folders, &leaf, post_id, |path| async move {
        let holders = crate::record::imaol::path_holders(db, &path)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(holders.iter().any(|d| d != post_id))
    })
    .await
    .map_err(AppError::Internal)
}

/// Where a persona's backfill of web addresses notes it's done (plans/WEB_ADDRESSES.md), and the
/// note: versioned, so a later fix to the backfill can run it again.
const WEB_PATHS_KV: &str = "web_paths";
const WEB_PATHS_BACKFILLED: &str = "backfilled-v1";

/// Web addresses for what a persona published before they existed (Curtis, 2026-10-11: "I have
/// hundreds of posts up already and I'd like them to have proper addresses"): every open post,
/// book and book page without a path is given the one its publish would have given it - the same
/// rules (`post_path`, and a book its notebook's folder) - oldest first, so on a clash the earlier
/// post keeps the plain path. Replies, rooms and sealed posts get none, as at publish. Once per
/// persona, on the node that acts for it, unless `force`d (the test rig). Returns how many paths
/// were given.
pub(crate) async fn backfill_paths(
    state: &AppState,
    only_root: Option<&str>,
    force: bool,
) -> anyhow::Result<usize> {
    let roots: Vec<String> = match only_root {
        Some(r) => vec![r.to_string()],
        None => crate::identity::hosted_roots(&state.node_db).await?,
    };
    let mut given = 0usize;
    for root in roots {
        if !crate::identity::is_agented(&state.node_db, &root).await.unwrap_or(false) {
            continue;
        }
        let data = match store::open_agented(state, &root).await {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!(root = %root, error = ?e, "path backfill: could not open");
                continue;
            }
        };
        if !force {
            let (noted, _) = data.private_registers(WEB_PATHS_KV).all().await?;
            if noted.iter().any(|r| r.key == WEB_PATHS_BACKFILLED && r.value == "yes") {
                continue;
            }
        }
        let n = backfill_persona(&data, &root).await?;
        data.private_registers(WEB_PATHS_KV).set(WEB_PATHS_BACKFILLED, "yes").await?;
        if n > 0 {
            tracing::info!(root = %root, paths = n, "gave published posts their web addresses");
            // The labels are on the chain; the address memo that answers `/at/` is the fold's
            // to write. Without this, a backfilled path named nothing until some unrelated
            // write folded the persona (CI, 2026-10-15: `/at/` still 404 five seconds on).
            crate::fold::fold_now(state, &root).await;
        }
        given += n;
    }
    Ok(given)
}

/// One persona's backfill (`backfill_paths`).
async fn backfill_persona(data: &store::Store, root: &str) -> Result<usize, AppError> {
    use ringtome_proto::registry::doc_format;
    let self_root = hex_fixed::<32>(root, "root")?;
    // The whole public shelf - posts, books and their pages - oldest first.
    const PAGE: i64 = 500;
    let mut posts = Vec::new();
    let mut after = None;
    loop {
        let page = crate::record::documents::public_docs(data.db(), after, PAGE).await?;
        let full = page.len() as i64 == PAGE;
        after = page.last().map(|p| (p.display_ms(), p.doc_id));
        posts.extend(page);
        if !full {
            break;
        }
    }
    posts.reverse();
    let drafts = bucket_map(data).await?;
    let mut given = 0usize;
    for post in posts {
        if post.trusted_only || post.reply_to.is_some() || post.format == Some(doc_format::ROOM) {
            continue;
        }
        let labels = data.public_annotations().of(root, &post.doc_id).await?;
        // Already given one - or sealed, whose labels are ciphertext and whose title isn't public.
        if labels
            .iter()
            .any(|r| r.key == crate::webpath::PATH_KEY || r.key == crate::annotations::SEALED_KEY)
        {
            continue;
        }
        let said_notebooks: Vec<String> =
            labels.iter().filter(|r| r.key == "bucket").map(|r| r.value.clone()).collect();
        let path = if post.format == Some(doc_format::BOOK) {
            // A book is its notebook's folder (ruling 6).
            let Some(folder) = crate::webpath::folder_of(&said_notebooks) else { continue };
            let db = data.db();
            let book = post.doc_id;
            crate::webpath::unique(&[], &folder, &book, |path| async move {
                let holders = crate::record::imaol::path_holders(db, &path)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                Ok(holders.iter().any(|d| *d != book))
            })
            .await
            .map_err(AppError::Internal)?
        } else {
            // The note it was published from, when its `published_from` says: its notebooks
            // and its words, as at publish. Without one, the post's own public notebook.
            let draft = labels
                .iter()
                .find(|r| r.key == store::PUBLISHED_FROM)
                .and_then(|r| hex_fixed::<16>(&r.value, "draft").ok())
                .unwrap_or(post.doc_id);
            let notebooks = drafts
                .get(&hex::encode(draft))
                .filter(|n| !n.is_empty())
                .cloned()
                .unwrap_or(said_notebooks);
            post_path(
                data,
                &self_root,
                &draft,
                &post.doc_id,
                post.part_of.is_some(),
                post.display_ms(),
                &notebooks,
            )
            .await?
        };
        data.public_annotations()
            .say(&self_root, &post.doc_id, crate::webpath::PATH_KEY, &path, true)
            .await?;
        given += 1;
    }
    Ok(given)
}

/// A draft's own labels, as publishing restates them wherever it posts - the public chain
/// (`replicate_annotations`) or a group's lane (roster.rs): its tags, past the cap and a reaction
/// on your own post left private; its fields, minus the draft's bookkeeping; the notebooks it's
/// filed in; and a `mention` for every user card in its words that names somebody else. Also
/// the words' count, for the length tag the caller decides on.
pub(crate) async fn draft_labels(
    data: &store::Store,
    self_root: &[u8; 32],
    draft_id: &[u8; 16],
) -> Result<(std::collections::BTreeSet<(String, String)>, Option<i64>), AppError> {
    // Refuse, never truncate (2026-08-31): a label past its cap is skipped with a warning
    // rather than quietly shortened - the draft's word is the author's word or nothing.
    // Tags cap at 32 characters, everything else at the wire's value cap.
    let fits = |k: &str, v: &str| -> bool {
        let ok = v.len() <= ringtome_proto::PublicAnnotation::MAX_VALUE_LEN
            && (k != ringtome_proto::PublicAnnotation::TAG_KEY
                || v.chars().count() <= ringtome_proto::PublicAnnotation::MAX_TAG_CHARS);
        if !ok {
            tracing::warn!(key = %k, chars = v.chars().count(),
                "a draft label is past its cap and stays private");
        }
        ok
    };
    let mut desired: std::collections::BTreeSet<(String, String)> = Default::default();
    let tags = data.annotations().tags(draft_id).await?;
    if tags.len() > REPLICATED_TAGS_CAP {
        tracing::warn!(
            cap = REPLICATED_TAGS_CAP,
            have = tags.len(),
            "a draft carries more tags than publish replicates; the rest stay private"
        );
    }
    // A reaction is for somebody else's post (2026-09-27): an emoji tag on your own draft
    // stays private, since every reader would drop it (annotations.rs `bounded`).
    for tag in tags
        .iter()
        .filter(|t| !crate::annotations::is_emoji_tag(t.trim()))
        .take(REPLICATED_TAGS_CAP)
    {
        if !tag.trim().is_empty() && fits("tag", tag) {
            desired.insert(("tag".into(), tag.clone()));
        }
    }
    for (field, value) in data.annotations().fields(draft_id).await? {
        // `published_as` is the draft's private bookkeeping (which post it minted) - a
        // fact about the draft, not a label on the post.
        if field == store::PROVENANCE {
            // The copy chain (PROJECT_PLAN's Copying a post): one statement per author it
            // descends from, never a JSON blob and never this persona's own root.
            for root in provenance_roots(&value) {
                if root != hex::encode(self_root) {
                    desired.insert((store::PROVENANCE.into(), root));
                }
            }
            continue;
        }
        if field == store::PUBLISHED_AS
            || field == store::PUBLISHED_HEAD
            || field == store::TRUSTED_KEY
            || field == store::PUBLISH_PLAN
            || field == store::PUBLISH_REFUSED
            || field == store::DISPLAY_DATE
            || field == store::SEAL_WISH
            || value.trim().is_empty()
            || !fits(&field, &value)
        {
            continue;
        }
        desired.insert((field, value));
    }
    let buckets = bucket_map(data).await?;
    for bucket in buckets.get(&hex::encode(draft_id)).cloned().unwrap_or_default() {
        if fits("bucket", &bucket) {
            desired.insert(("bucket".into(), bucket));
        }
    }
    // The user cards in the words (2026-09-06): each `:::user id=/id/...:::` becomes a
    // `mention=<root>` statement about the post - the label lane carrying "this post
    // names you", diffed like every other label so an edit that drops the card takes the
    // statement back. A card naming the author says nothing: you cannot mention yourself.
    let mut words = None;
    let docs = data.documents();
    if let Some(doc) = docs.one(draft_id).await? {
        let format = doc
            .display_head()
            .map(|h| crate::record::documents::Format::from_wire(h.header.format))
            .unwrap_or(crate::record::documents::Format::Plaintext);
        if format.is_mergeable_text() {
            if let Some(body) = docs.resolved(&doc).await?.body {
                words = Some(crate::record::documents::word_count(&body));
                let cards = if format == crate::record::documents::Format::Marquee {
                    crate::record::bake::mentions(&body)
                } else {
                    Vec::new()
                };
                for named in cards {
                    if &named != self_root {
                        desired.insert((
                            ringtome_proto::PublicAnnotation::MENTION_KEY.into(),
                            hex::encode(named),
                        ));
                    }
                }
            }
        }
    }
    Ok((desired, words))
}

async fn replicate_annotations(
    state: &AppState,
    data: &store::Store,
    self_root: &[u8; 32],
    draft_id: &[u8; 16],
    post_id: &[u8; 16],
    seal_of: Option<([u8; 32], [u8; 16])>,
    // When the post gets a web address: the date an untitled one's path starts with.
    pathed: Option<i64>,
) -> Result<Vec<(String, ringtome_proto::SignedEntry)>, AppError> {
    let in_book = crate::record::documents::public_part_of(data.db(), post_id).await?.is_some();
    let (mut desired, words) = draft_labels(data, self_root, draft_id).await?;
    // The implicit tags (`documents::IMPLICIT_TAGS`): what the post carries, said as ordinary
    // tags - outside the cap, so a draft's own thirty-two never crowd them out. A republish that
    // drops the last picture retracts "image" like any tag the draft stopped carrying. A book's
    // page says none of them, nor a length (Curtis, 2026-10-02): a page is read inside its book,
    // and the book's own tags are its title page's, chosen by hand.
    if !in_book {
        for tag in crate::record::documents::public_implicit_tags(data.db(), post_id).await? {
            desired.insert(("tag".into(), tag.into()));
        }
    }
    let fields = data.annotations().fields(draft_id).await?;
    // A sealed post's labels seal under its key (ruling 7): the mint left the key on the
    // draft, the parent's for a reply under the parent's seal.
    let post_key: Option<[u8; 32]> = fields
        .iter()
        .find(|(f, _)| f.as_str() == store::TRUSTED_KEY)
        .and_then(|(_, v)| hex_fixed::<32>(v, "post key").ok());
    // A post for the people mentioned says so, as a sealed label (Contact tags, ruling 5;
    // Curtis, 2026-09-14: the named reader's card read "trusted only"): the people in the
    // room can open it and see why they are there, and nobody else can read it at all. A
    // contact-tag audience says nothing - the tag is the author's private business.
    if post_key.is_some()
        && fields.iter().any(|(f, v)| {
            f.as_str() == store::AUDIENCE && v.trim() == crate::postkeys::MENTIONED_AUDIENCE
        })
    {
        desired.insert((store::AUDIENCE.into(), crate::postkeys::MENTIONED_AUDIENCE.into()));
    }
    // Where the post came from (slice 3 of the `/ringtome/` links, 2026-09-28): a link to the draft
    // resolves to this post from now on, for anyone (store.rs `PUBLISHED_FROM`).
    desired.insert((store::PUBLISHED_FROM.into(), hex::encode(draft_id)));
    // A post's length; a room is a place to talk, not a read, so it has none.
    if let Some(words) = words {
        let post_format = crate::record::documents::public_head(data.db(), post_id)
            .await?
            .map(|h| crate::record::documents::Format::from_wire(h.format));
        let reads = matches!(
            post_format,
            Some(
                crate::record::documents::Format::Marquee
                    | crate::record::documents::Format::Plaintext
            )
        );
        if let Some(length) =
            crate::record::documents::length_tag(words).filter(|_| reads && !in_book)
        {
            desired.insert(("tag".into(), length.into()));
        }
    }
    let buckets = bucket_map(data).await?;
    // Its web address (webpath.rs): the one it was given, or one made now - best-effort, like
    // every label here: an address must not unsay the words.
    if let Some(date_ms) = pathed.filter(|_| post_key.is_none()) {
        let notebooks = buckets.get(&hex::encode(draft_id)).cloned().unwrap_or_default();
        match post_path(data, self_root, draft_id, post_id, in_book, date_ms, &notebooks).await {
            Ok(path) => {
                desired.insert((crate::webpath::PATH_KEY.into(), path));
            }
            Err(e) => tracing::warn!(error = ?e, "no web address for this post"),
        }
    }
    let fresh = restate_labels(data, self_root, post_id, &desired, post_key).await?;
    // A mention inside a sealed post reaches only someone who could read it (ruling 7):
    // the seal's holder must publish trust for them, or the notice would say "you were
    // mentioned somewhere you cannot go".
    let admits: Option<std::collections::HashSet<String>> = if post_key.is_some() {
        let self_hex = hex::encode(self_root);
        let (holder_hex, key_doc_hex) = seal_of
            .map(|(a, d)| (hex::encode(a), hex::encode(d)))
            .unwrap_or_else(|| (self_hex.clone(), hex::encode(post_id)));
        // The seal's audience if it has one (Contact tags, ruling 4), else the holder's trust.
        let members = match crate::postkeys::audience(&state.node_db, &holder_hex, &key_doc_hex)
            .await
            .ok()
            .flatten()
        {
            Some(tag) => {
                crate::idface::audience_members(state, &holder_hex, &key_doc_hex, &tag).await
            }
            None => {
                let edges = if holder_hex == self_hex {
                    crate::record::imaol::published_edges(data.db()).await.ok()
                } else {
                    match state.user_dbs.get(&holder_hex).await {
                        Ok(Some(db)) => crate::record::imaol::published_edges(&db).await.ok(),
                        _ => None,
                    }
                };
                edges
                    .map(|e| {
                        e.into_iter()
                            .filter(|(_, v)| v.edge.trust.is_some())
                            .map(|(k, _)| k)
                            .collect()
                    })
                    .unwrap_or_default()
            }
        };
        Some(members)
    } else {
        None
    };
    let mut fresh_mentions = Vec::new();
    for (k, v, signed) in fresh {
        if k != ringtome_proto::PublicAnnotation::MENTION_KEY {
            continue;
        }
        if let Some(admits) = &admits {
            if !admits.contains(&v) {
                continue;
            }
        }
        fresh_mentions.push((v, signed));
    }
    Ok(fresh_mentions)
}

/// The mention notice's envelope road (2026-09-06): every card minted fresh by this
/// publish is sealed to the persona it names, with the statement as evidence - the
/// tagged notice's shape, pointed the other way. The recipient's gate drops it when they
/// already pull this author (the derived fold speaks there); best-effort beside the words,
/// knocked eagerly like a share's.
async fn mention_notices(
    state: &AppState,
    data: &store::Store,
    root: &str,
    mentions: Vec<(String, ringtome_proto::SignedEntry)>,
) {
    crate::outbox::queue_notices(
        state,
        data,
        root,
        mentions,
        ringtome_proto::deliver::notice_kind::MENTIONED,
    )
    .await;
}

#[derive(serde::Serialize)]
struct PeersResponse {
    /// Known peer endpoint ids for this identity, liveliest first (most recently synced,
    /// never-synced last). The client's `?via=` hints come from the head of this list;
    /// serving a few extra leaves the cap (a URL-length and linkage dial, not a data one)
    /// where it belongs, in the minting code.
    peers: Vec<String>,
}

/// The identity's known peers, for minting `?via=` hints (Addressing: hints are keys, never
/// addresses, biased toward nodes recently seen alive). Session-gated like `/api/node`: only
/// this node's own users compose addresses here.
async fn peers_handler(
    _session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<PeersResponse>, AppError> {
    // Any persona this node HOSTS, not just this account's: a member minting an address for
    // someone their node serves needs that persona's entry points too, and these are
    // transport keys that serving records publish anyway. A root we don't host has no
    // honest answer here.
    if !super::is_hosted(&state.node_db, &root).await? {
        return Err(AppError::NotFound(crate::msg!(
            "identity.routes.this-node-doesnt-host-that",
            "not here"
        )));
    }
    let peers = crate::net::sync::liveliest_peers(&state.node_db, &root, 16).await?;
    Ok(Json(PeersResponse { peers }))
}

async fn keys_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<CrownResponse>, AppError> {
    super::require_owned(&state.node_db, &session.account.id, &root).await?;
    let db = state.user_dbs.held(&root).await.map_err(AppError::Internal)?;
    let tree = imaol::load_key_tree(&db, &root).await?;

    // Device names, best-effort: the labels are decoration on this response, so a store that
    // won't open (no epoch keys yet, say) degrades to unnamed keys, never to a failed read.
    let names = match store::open(&state, &session.account.id, &root).await {
        Ok(data) => data.devices().all().await.unwrap_or_default(),
        Err(_) => Default::default(),
    };

    // This node's own leaf, best-effort for the same reason: without it, keys render with no
    // removal affordance rather than failing the screen.
    let this_leaf =
        super::load_signing_key(&state.node_db, &state.keystore, &session.account.id, &root)
            .await
            .ok()
            .map(|k| k.verifying_key().to_bytes());

    let mut keys: Vec<KeyInfo> = tree
        .members()
        .map(|(pk, status)| {
            let pubkey = hex::encode(pk);
            let name = names.get(&pubkey).cloned();
            // Removal is an authority fact, so the crown decides it: self-retirement for this
            // node's own leaf, either disposition for keys it is strictly senior to - and only
            // over active keys, because the revoked have nothing left to remove.
            let removal = match (status, this_leaf) {
                (KeyStatus::Active, Some(me)) if *pk == me => Some("self"),
                (KeyStatus::Active, Some(me)) if tree.is_senior(&me, pk) => Some("senior"),
                _ => None,
            };
            KeyInfo {
                pubkey,
                status: status.name(),
                rank_path: tree.rank_path(pk).unwrap_or_default().to_vec(),
                name,
                removal,
            }
        })
        .collect();
    // Responsibility order: lexicographic rank paths ARE the tree's seniority order, and they
    // put every parent immediately before its subtree - root first, spare key second, each
    // inviter directly above the computers it vouched for. The canonical display order for
    // every key screen, decided once here.
    keys.sort_by(|a, b| a.rank_path.cmp(&b.rank_path));

    Ok(Json(CrownResponse { root_pubkey: root, keys, forks: tree.forks().len() }))
}

// ---------------------------------------------------------------------------------------------
// Private chains: the member-only KV + set store.

#[derive(Deserialize)]
struct PrivateKvPut {
    value: String,
}

#[derive(Serialize)]
struct PrivateWriteResponse {
    seq: u64,
    entry_hash: String,
}

/// The registers whose values are how far a persona has read (`rooms_seen`, `rss_seen`, and the
/// bell's `notifications_seen`, POLISH_AUDIT 2026-12-19: "mark all read" from a page holding an
/// older list wrote its newest time over a newer one another computer had written): a
/// stamp that only goes forward (2026-10-31, Curtis: "the chat notification system is
/// erroneously notifying me about the last chat message from Rob ... again and again"). A room
/// page opens on the history it kept from last time, and wrote that page's newest stamp before
/// the node's own read replaced it - so a line already read went back to unread for a few
/// seconds, and the attention watcher announced it again each time.
const READ_STAMPS: [&str; 3] = [ROOMS_SEEN, crate::feedreader::SEEN, "notifications_seen"];

/// The later of the stamp asked for and the stamp already held. A value that is not a number
/// is written as asked.
async fn newest_stamp(
    data: &store::Store,
    collection: &str,
    key: &str,
    asked: &str,
) -> Result<String, AppError> {
    let Ok(asked_ms) = asked.trim().parse::<i64>() else { return Ok(asked.to_string()) };
    let (held, _) = data.private_registers(collection).all().await?;
    let held_ms = held
        .iter()
        .find(|r| r.key == key)
        .and_then(|r| r.value.trim().parse::<i64>().ok())
        .unwrap_or(i64::MIN);
    Ok(asked_ms.max(held_ms).to_string())
}

/// Set one register in a private collection (LWW per key).
async fn private_kv_put_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, collection, key)): Path<(String, String, String)>,
    Json(req): Json<PrivateKvPut>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let value = if READ_STAMPS.contains(&collection.as_str()) {
        newest_stamp(&data, &collection, &key, &req.value).await?
    } else {
        req.value.clone()
    };
    let signed = data.private_registers(&collection).set(&key, &value).await?;
    // A contact dial's 200 means the dial COUNTS (2026-08-25): the memo derives from this
    // write asynchronously (the nudged sweep), and "follow, then open your feed" raced it -
    // on a slow machine a publish could fire into a follower list that did not yet name the
    // person who just followed. Drain the fold lane before answering, for exactly the
    // memo-bearing collections; every other private register keeps the fast path.
    if collection.starts_with("contact:") || collection == "comments" {
        crate::fold::fold_now(&state, &root).await;
    }
    // Trusting someone to moderate (plans/MODERATION.md): what the node refuses is worked out
    // again - an administrator's lists are the node's.
    if collection.starts_with("contact:") && key == crate::moderation::MODERATES {
        let state = state.clone();
        tokio::spawn(async move { crate::moderation::recompute(&state).await });
    }
    // Promotion (PROJECT_PLAN's Peeks, ruling 7): a dial on a persona this node holds only as a PEEK is
    // the demand signal for the whole mirror - fetched now, bounded by the page's patience,
    // so "follow, then open their page" finds their history rather than the next beat.
    if let Some(foreign) = collection.strip_prefix("contact:") {
        // Trusting someone to moderate is a dial too (plans/MODERATION.md): their list must arrive.
        let dialed = (matches!(key.as_str(), "interest" | "trust" | "interest_rebroadcasts")
            && !req.value.trim().is_empty())
            || (key == crate::moderation::MODERATES && req.value == "yes");
        // A never-fetched persona too (Curtis, 2026-09-05): a trust dial turned from a
        // notification's chip is a relationship, and the identity behind it must be held.
        // A full mirror that simply holds no posts is neither, and is left alone (the
        // first rig run under this hook re-fetched every quiet friend on every dial).
        // "Was a peek" is what the fetch ladder REMEMBERS, not what the dials say now: the
        // fold above has just written this very dial, so the relationships already call the
        // persona followed while the mirror still holds only a peek's chains.
        let unheld = matches!(state.user_dbs.get(foreign).await, Ok(None));
        if dialed && (unheld || state.peeked.is_behind(foreign)) {
            // Waited for briefly, then DETACHED - never aborted (the fetch ladder's own
            // discipline): a dial must answer in a moment even when the persona's nodes
            // are slow or dark, and a fetch that lands late just leaves a warmer mirror.
            let task_state = state.clone();
            let task_foreign = foreign.to_string();
            let mut fetch = tokio::spawn(async move {
                crate::idface::promote_peek(&task_state, &task_foreign).await
            });
            match tokio::time::timeout(std::time::Duration::from_millis(2500), &mut fetch).await {
                Ok(done) => {
                    tracing::info!(foreign = %foreign, promoted = ?done.ok(), "a dial promoted a peek")
                }
                Err(_) => {
                    tracing::info!(foreign = %foreign, "a dial's fetch still in flight - detached")
                }
            }
        }
    }
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(Serialize)]
struct PrivateKvListResponse {
    values: Vec<private::RegisterValue>,
    /// Records on this node's chains that none of our epoch keys open. Nonzero is worth showing
    /// a user: it means history from outside this key's membership era.
    undecryptable: u64,
}

/// The materialized registers of one private collection.
#[derive(serde::Serialize)]
struct ImplicitListResponse {
    edges: Vec<crate::edgegraph::ImplicitRow>,
}

/// The persona's implicit relationships - the friend-of-friend fold, served raw so the UI
/// can explain a suggestion ("high-trust connection of X, who vouches for 400 people")
/// rather than assert a score.
async fn implicit_list_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<ImplicitListResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let edges = crate::edgegraph::implicit_of(data.db()).await.map_err(AppError::Internal)?;
    Ok(Json(ImplicitListResponse { edges }))
}

#[derive(serde::Serialize)]
struct SuggestedListResponse {
    suggestions: Vec<crate::speculative::Suggested>,
}

/// The suggested shelf: friends-of-friends this reader's rollup admits AND whose chains the
/// acquisition pass has landed. `store::open` is the ownership gate, same as `implicit` -
/// the rollup composed through this reader's private dials, so only this reader reads it.
async fn suggested_list_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<SuggestedListResponse>, AppError> {
    store::open(&state, &session.account.id, &root).await?;
    let suggestions = crate::speculative::suggested_for(&state.node_db, &root)
        .await
        .map_err(AppError::Internal)?;
    Ok(Json(SuggestedListResponse { suggestions }))
}

async fn private_kv_list_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, collection)): Path<(String, String)>,
) -> Result<Json<PrivateKvListResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let (values, undecryptable) = data.private_registers(&collection).all().await?;
    Ok(Json(PrivateKvListResponse { values, undecryptable }))
}

#[derive(Deserialize)]
struct PrivateSetAdd {
    element: String,
    value: Option<String>,
}

/// Add an element to a private set (LWW-element-set: one entry per element, add/remove race
/// resolves by timestamp).
async fn private_set_add_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, collection)): Path<(String, String)>,
    Json(req): Json<PrivateSetAdd>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.private_set(&collection).add(&req.element, req.value).await?;
    if collection == crate::moderation::OVERRULES {
        let state = state.clone();
        tokio::spawn(async move { crate::moderation::recompute(&state).await });
    }
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Remove an element from a private set.
async fn private_set_remove_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, collection, element)): Path<(String, String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.private_set(&collection).remove(&element).await?;
    if collection == crate::moderation::OVERRULES {
        let state = state.clone();
        tokio::spawn(async move { crate::moderation::recompute(&state).await });
    }
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

// ---------------------------------------------------------------------------------------------
// Versioned documents (the notes app).

pub(crate) fn hex_fixed<const N: usize>(s: &str, what: &str) -> Result<[u8; N], AppError> {
    hex::decode(s).ok().and_then(|b| <[u8; N]>::try_from(b).ok()).ok_or_else(|| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.bad-what-expected-hex-chars",
            "bad {what} (expected {chars} hex chars)",
            what = what,
            chars = N * 2
        ))
    })
}

/// Parse the wire `format` string ("plaintext" | "marquee"), defaulting to plaintext when absent.
fn parse_format(s: &Option<String>) -> Result<crate::record::documents::Format, AppError> {
    match s {
        None => Ok(crate::record::documents::Format::Plaintext),
        Some(s) => crate::record::documents::Format::parse(s).ok_or_else(|| {
            AppError::BadRequest(crate::msg!(
                "identity.routes.unknown-format-s-plaintext-marquee",
                "unknown format {s:?} (plaintext | marquee)",
                s = s
            ))
        }),
    }
}

#[derive(Deserialize)]
struct DocCreate {
    title: String,
    body: String,
    format: Option<String>,
}

#[derive(Serialize)]
struct DocCreated {
    doc_id: String,
    version: String,
}

/// Create a document: mint its id, save the genesis version.
/// The roots a stored provenance field names, as hex - a JSON array, anything else empty.
pub(crate) fn provenance_roots(value: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(value)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.len() == 64 && r.chars().all(|c| c.is_ascii_hexdigit()))
        .collect()
}

#[derive(Deserialize)]
struct DocCopy {
    /// The source's author, hex - this persona for one of its own notes or posts.
    author: String,
    doc_id: String,
    /// Where the copy is filed; `new` says the bucket is to be defined first.
    bucket: String,
    #[serde(default)]
    new: bool,
    /// The source is one of this persona's PRIVATE notes rather than a public post.
    #[serde(default)]
    private: bool,
}

/// What the copy door learned about a public source before copying it.
struct PublicSource {
    title: String,
    body: Vec<u8>,
    format: crate::record::documents::Format,
    tags: Vec<String>,
    inherited: Vec<String>,
    sealed: bool,
}

/// Read a public post as the copy door sees it: head, words through the body door (sealed
/// posts included, for those who may), the author's own tags and provenance statements.
async fn read_public_source(
    state: &AppState,
    session: &Session,
    author_hex: &str,
    doc_hex: &str,
    doc_id: &[u8; 16],
) -> Result<PublicSource, AppError> {
    let head = match crate::fragments::serving_header(&state.node_db, author_hex, doc_id)
        .await
        .ok()
        .flatten()
    {
        Some(h) => Some((h.title, h.format, h.trusted_only)),
        None => held_public_header(state, author_hex, doc_hex)
            .await?
            .map(|h| (h.title, h.format, h.trusted_only)),
    };
    let Some((title, format, sealed)) = head else {
        return Err(AppError::NotFound(crate::msg!(
            "identity.routes.no-such-post-to-copy",
            "no such post to copy"
        )));
    };
    let format = crate::record::documents::Format::from_wire(format);
    let resp = crate::idface::public_doc_bytes(
        state,
        &Some(session.clone()),
        author_hex,
        doc_hex,
        false,
        None,
        None,
    )
    .await?;
    if resp.status() != StatusCode::OK {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.those-words-arent-readable-here",
            "those words aren't readable here yet"
        )));
    }
    // A sealed post's title rides beside its words (ruling 5): take it for the copy.
    let title = resp
        .headers()
        .get(crate::idface::SEALED_TITLE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| hex::decode(h).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or(title);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("reading the source body: {e}")))?
        .to_vec();
    // The body door just admitted this reader to the words, so the sealed labels are
    // theirs to copy too (ruling 7).
    let known = crate::annotations::for_post_admitted(state, author_hex, doc_hex)
        .await
        .map_err(AppError::Internal)?;
    let own: Vec<&crate::annotations::KnownAnnotation> =
        known.iter().filter(|a| a.annotator == author_hex).collect();
    let tags = own.iter().filter(|a| a.key == "tag").map(|a| a.value.clone()).collect();
    let inherited =
        own.iter().filter(|a| a.key == store::PROVENANCE).map(|a| a.value.clone()).collect();
    Ok(PublicSource { title, body, format, tags, inherited, sealed })
}

/// The chain a copy carries: the source's author when that is somebody else, then everyone
/// the source descended from - each once, never yourself.
fn provenance_chain(
    root: &str,
    author_hex: &str,
    inherited: &[String],
    extra: &[String],
) -> Vec<String> {
    let mut chain: Vec<String> = Vec::new();
    if author_hex != root {
        chain.push(author_hex.to_string());
    }
    for r in inherited.iter().chain(extra.iter()) {
        if r != root && !chain.contains(r) {
            chain.push(r.clone());
        }
    }
    chain
}

/// Mint one private note from a source's words: the bucket is already defined. The
/// embedded media (Curtis, 2026-09-08): a published body's twins become the copier's own
/// media documents - the twin's bytes through the body door, into the ingest queue like an
/// upload (it crushes, thumbs and encrypts them), filed in the same bucket with the same
/// provenance - and the copy's words point at them, in the picker's own private spelling,
/// so the copy is whole on its own and the bake mints fresh twins when it is posted. A
/// twin that will not open stays the source's: the link still works for those who may.
#[allow(clippy::too_many_arguments)] // a copy IS these facts; a params struct would name them worse
async fn mint_copy(
    state: &AppState,
    session: &Session,
    data: &store::Store,
    root: &str,
    author_hex: &str,
    title: &str,
    body: Vec<u8>,
    format: crate::record::documents::Format,
    tags: &[String],
    chain: &[String],
    sealed: bool,
    bucket: &str,
    rewrite_media: bool,
) -> Result<[u8; 16], AppError> {
    let provenance = (!chain.is_empty()).then(|| serde_json::to_string(chain).unwrap_or_default());
    let mut body = body;
    if rewrite_media && format == crate::record::documents::Format::Marquee {
        let text = String::from_utf8_lossy(&body).into_owned();
        let mut swaps: Vec<(String, String)> = Vec::new();
        for (target, twin) in crate::record::bake::public_media_refs(&text, author_hex) {
            let twin_hex = hex::encode(twin);
            let resp = crate::idface::public_doc_bytes(
                state,
                &Some(session.clone()),
                author_hex,
                &twin_hex,
                false,
                None,
                None,
            )
            .await?;
            if resp.status() != StatusCode::OK {
                continue;
            }
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .map_err(|e| AppError::Internal(anyhow::anyhow!("reading a twin: {e}")))?;
            let media_doc = crate::record::documents::new_doc_id();
            state
                .ingest
                .enqueue(
                    &state.node_db,
                    crate::ingest::Upload {
                        account: &session.account.id.to_string(),
                        root,
                        doc_id: media_doc,
                        parents: &[],
                        title,
                        bytes: &bytes,
                        audio: None,
                    },
                )
                .await?;
            data.buckets().place(&media_doc, bucket).await?;
            if let Some(p) = &provenance {
                data.annotations().set_field(&media_doc, store::PROVENANCE, p).await?;
            }
            let tail = target
                .split_once("/body")
                .map(|(_, t)| format!("/body{t}"))
                .unwrap_or_else(|| "/body".to_string());
            swaps.push((
                target.clone(),
                format!("/api/identity/{root}/docs/{}{tail}", hex::encode(media_doc)),
            ));
        }
        if !swaps.is_empty() {
            body = crate::record::bake::rewrite(&text, &swaps).into_bytes();
        }
    }
    let (new_doc, _version) = data.documents().create(title, &body, format).await?;
    data.buckets().place(&new_doc, bucket).await?;
    for tag in tags {
        if let Err(e) = data.annotations().tag(&new_doc, tag).await {
            tracing::debug!(error = ?e, "a copied tag did not take");
        }
    }
    if let Some(p) = &provenance {
        data.annotations().set_field(&new_doc, store::PROVENANCE, p).await?;
    }
    // The kindness (Curtis, 2026-09-08): a copy of a sealed post wishes to stay sealed, so a
    // publish that names no wish keeps it for trusted readers; the wish is the copier's to
    // clear.
    if sealed {
        data.annotations().set_field(&new_doc, store::SEAL_WISH, "yes").await?;
    }
    Ok(new_doc)
}

/// A published book's table, as the copy door reads it (books.rs writes it).
#[derive(Deserialize, Default)]
struct TableIn {
    #[serde(default)]
    title: String,
    #[serde(default)]
    cover: Option<PageIn>,
    #[serde(default)]
    sections: Vec<SectionIn>,
    #[serde(default)]
    pages: Vec<PageIn>,
}
#[derive(Deserialize, Default)]
struct SectionIn {
    #[serde(default)]
    title: String,
    #[serde(default)]
    pages: Vec<PageIn>,
    #[serde(default)]
    sections: Vec<SectionIn>,
}
#[derive(Deserialize, Default)]
struct PageIn {
    #[serde(default)]
    post: String,
}

/// Copy one page of a book under `parent`, in the tree's order.
#[allow(clippy::too_many_arguments)]
async fn copy_page(
    state: &AppState,
    session: &Session,
    data: &store::Store,
    root: &str,
    self_root: &[u8; 32],
    author_hex: &str,
    page: &PageIn,
    bucket: &str,
    parent: &[u8; 16],
    book_chain: &[String],
) -> Result<(), AppError> {
    let Ok(doc_id) = hex_fixed::<16>(&page.post, "page") else { return Ok(()) };
    let src = match read_public_source(state, session, author_hex, &page.post, &doc_id).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(error = ?e, page = %page.post, "a page would not copy; the book goes on without it");
            return Ok(());
        }
    };
    let chain = provenance_chain(root, author_hex, &src.inherited, book_chain);
    let note = mint_copy(
        state, session, data, root, author_hex, &src.title, src.body, src.format, &src.tags,
        &chain, src.sealed, bucket, true,
    )
    .await?;
    data.taxonomies().place(parent, self_root, &note, None).await?;
    Ok(())
}

/// A section of a book: its own taxonomy under `parent`, its pages and sub-sections inside.
#[allow(clippy::too_many_arguments)]
fn copy_section<'a>(
    state: &'a AppState,
    session: &'a Session,
    data: &'a store::Store,
    root: &'a str,
    self_root: &'a [u8; 32],
    author_hex: &'a str,
    section: &'a SectionIn,
    bucket: &'a str,
    parent: &'a [u8; 16],
    book_chain: &'a [String],
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AppError>> + Send + 'a>> {
    Box::pin(async move {
        let node = data.taxonomies().create(&section.title).await?;
        data.taxonomies().place(parent, self_root, &node, None).await?;
        for page in &section.pages {
            copy_page(
                state, session, data, root, self_root, author_hex, page, bucket, &node, book_chain,
            )
            .await?;
        }
        for sub in &section.sections {
            copy_section(
                state, session, data, root, self_root, author_hex, sub, bucket, &node, book_chain,
            )
            .await?;
        }
        Ok(())
    })
}

/// POST `/api/identity/{root}/docs/copy` - copy a post into private notes (Curtis,
/// 2026-09-08): any post, yours or anyone's, public or one of your own private notes,
/// becomes a fresh private note in the bucket you name - title, words, format, and the
/// author's own tags - with a PROVENANCE stack: the source's author (when that is somebody
/// else) and everyone the source itself descended from, oldest first, so a chain of copies
/// carries every author along. The words come through the body door, sealed posts
/// included, so a copy is exactly what you could read.
///
/// A BOOK copies whole (Curtis's ruling, 2026-09-08): never into an existing bucket - the
/// door asks for a fresh notebook, rebuilds the book's tree in it (the wiki root named for
/// the notebook, a taxonomy per section, the pages in order, each a copy with the chain),
/// and switches the notebook to book mode, so the copier can roll it out as their own.
async fn docs_copy_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<DocCopy>,
) -> Result<Json<DocCreated>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let self_root = hex_fixed::<32>(&root, "root")?;
    let author_hex = req.author.to_lowercase();
    let doc_hex = req.doc_id.to_lowercase();
    let doc_id = hex_fixed::<16>(&doc_hex, "doc id")?;
    // A followed feed's item (plans/RSS.md, _Feed items are posts_): its words from the feed
    // reader's cache, with the reader's own tags on it, and where it came from at its foot - a
    // feed has no root for the provenance stack to name.
    if let Some(src) = crate::feedreader::copy_source(&state.node_db, &root, &author_hex, &doc_hex)
        .await
        .map_err(AppError::Internal)?
    {
        if req.new {
            data.buckets().define(&req.bucket, "default").await?;
        }
        let new_doc = mint_copy(
            &state,
            &session,
            &data,
            &root,
            &root,
            &src.title,
            src.note_body().into_bytes(),
            crate::record::documents::Format::Marquee,
            &src.tags,
            &[],
            false,
            &req.bucket,
            false,
        )
        .await?;
        return Ok(Json(DocCreated { doc_id: hex::encode(new_doc), version: String::new() }));
    }
    if req.private {
        if author_hex != root {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.a-private-note-is-your-own",
                "a private note to copy must be one of your own"
            )));
        }
        let docs = data.documents();
        let doc = docs.one(&doc_id).await?.ok_or_else(|| {
            AppError::NotFound(crate::msg!(
                "identity.routes.no-such-note-to-copy",
                "no such note to copy"
            ))
        })?;
        let format = doc
            .display_head()
            .map(|h| crate::record::documents::Format::from_wire(h.header.format))
            .unwrap_or(crate::record::documents::Format::Plaintext);
        // Words, or a drawing (DRAWING.md): duplicating a drawing is this same door - its strokes,
        // tags and provenance carried to a new drawing, as a note's words are.
        if !matches!(
            format,
            crate::record::documents::Format::Marquee
                | crate::record::documents::Format::Plaintext
                | crate::record::documents::Format::Drawing
        ) {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.only-words-copy",
                "only a post of words copies into notes"
            )));
        }
        let resolved = docs.resolved(&doc).await?;
        let body = resolved.body.ok_or_else(|| {
            AppError::BadRequest(crate::msg!(
                "identity.routes.those-words-havent-arrived",
                "those words haven't arrived on this computer yet"
            ))
        })?;
        let tags = data.annotations().tags(&doc_id).await?;
        let inherited = data
            .annotations()
            .field(&doc_id, store::PROVENANCE)
            .await?
            .map(|v| provenance_roots(&v))
            .unwrap_or_default();
        let sealed = data
            .annotations()
            .field(&doc_id, store::SEAL_WISH)
            .await?
            .is_some_and(|v| v.trim() == "yes");
        if req.new {
            data.buckets().define(&req.bucket, "default").await?;
        }
        let chain = provenance_chain(&root, &author_hex, &inherited, &[]);
        let new_doc = mint_copy(
            &state,
            &session,
            &data,
            &root,
            &author_hex,
            &resolved.title,
            body.into_bytes(),
            format,
            &tags,
            &chain,
            sealed,
            &req.bucket,
            false,
        )
        .await?;
        return Ok(Json(DocCreated { doc_id: hex::encode(new_doc), version: String::new() }));
    }
    let src = read_public_source(&state, &session, &author_hex, &doc_hex, &doc_id).await?;
    // A room is a conversation, not a note (Curtis, 2026-09-18): its post does not copy.
    if src.format == crate::record::documents::Format::Room {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-room-doesnt-copy",
            "a room can't be copied"
        )));
    }
    if src.format == crate::record::documents::Format::Book {
        if !req.new {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.a-book-copies-into-a-fresh",
                "a book copies whole into a fresh notebook, so name a new one"
            )));
        }
        let table: TableIn = serde_json::from_slice(&src.body)
            .map_err(|e| AppError::Internal(anyhow::anyhow!("reading the book's table: {e}")))?;
        data.buckets().define(&req.bucket, "default").await?;
        let book_chain = provenance_chain(&root, &author_hex, &src.inherited, &[]);
        let tree = data.taxonomies().create(&format!("wiki:{}", req.bucket)).await?;
        // The cover is a page the table also lists (its first); each post copies once.
        let mut seen: std::collections::HashSet<String> = Default::default();
        if let Some(cover) = &table.cover {
            seen.insert(cover.post.clone());
            copy_page(
                &state,
                &session,
                &data,
                &root,
                &self_root,
                &author_hex,
                cover,
                &req.bucket,
                &tree,
                &book_chain,
            )
            .await?;
        }
        for page in table.pages.iter().filter(|p| seen.insert(p.post.clone())) {
            copy_page(
                &state,
                &session,
                &data,
                &root,
                &self_root,
                &author_hex,
                page,
                &req.bucket,
                &tree,
                &book_chain,
            )
            .await?;
        }
        for section in &table.sections {
            copy_section(
                &state,
                &session,
                &data,
                &root,
                &self_root,
                &author_hex,
                section,
                &req.bucket,
                &tree,
                &book_chain,
            )
            .await?;
        }
        data.private_registers(crate::books::BOOKS_KV)
            .set(&req.bucket, &serde_json::json!({ "mode": "book" }).to_string())
            .await?;
        let _ = table.title;
        return Ok(Json(DocCreated { doc_id: hex::encode(tree), version: String::new() }));
    }
    if !matches!(
        src.format,
        crate::record::documents::Format::Marquee | crate::record::documents::Format::Plaintext
    ) {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.only-words-copy",
            "only a post of words copies into notes"
        )));
    }
    if req.new {
        data.buckets().define(&req.bucket, "default").await?;
    }
    let chain = provenance_chain(&root, &author_hex, &src.inherited, &[]);
    let new_doc = mint_copy(
        &state,
        &session,
        &data,
        &root,
        &author_hex,
        &src.title,
        src.body,
        src.format,
        &src.tags,
        &chain,
        src.sealed,
        &req.bucket,
        true,
    )
    .await?;
    Ok(Json(DocCreated { doc_id: hex::encode(new_doc), version: String::new() }))
}

#[derive(Deserialize)]
struct RssRebroadcast {
    /// Into this group (hex); to everyone when absent.
    #[serde(default)]
    group: Option<String>,
}

/// POST `/api/identity/{root}/rss/{feed}/{item}/rebroadcast` - a followed feed's item, made a post
/// of the persona's own (plans/RSS.md, ruled 2026-10-27: the full text): a draft in their feed's
/// notebook with the item's title and words, where it came from beneath them, their own tags on it,
/// and the source as its fields - which publishing states as the post's labels, so every reader's
/// card says "via" the feed and can follow it. The card publishes the draft as the composer does,
/// to everyone or into the group; this answers the draft. Once per item and place.
async fn rss_rebroadcast_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, feed, item)): Path<(String, String, String)>,
    Json(req): Json<RssRebroadcast>,
) -> Result<Json<DocCreated>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let author = format!("{}{feed}", crate::feedreader::AUTHOR);
    let src = crate::feedreader::copy_source(&state.node_db, &root, &author, &item)
        .await
        .map_err(AppError::Internal)?
        .ok_or_else(|| {
            AppError::NotFound(crate::msg!(
                "feedreader.no-item",
                "that item isn't in a feed you follow"
            ))
        })?;
    let to = match req.group.as_deref() {
        Some(g) => hex::encode(hex_fixed::<16>(g, "group")?),
        None => "everyone".to_string(),
    };
    crate::feedreader::note_rebroadcast(&data, &feed, &item, &to).await?;
    let draft = mint_copy(
        &state,
        &session,
        &data,
        &root,
        &root,
        &src.title,
        src.words.clone().into_bytes(),
        crate::record::documents::Format::Marquee,
        &src.tags,
        &[],
        false,
        "feed",
        false,
    )
    .await?;
    for (key, value) in [
        (crate::feedreader::SOURCE_FEED, &src.feed_url),
        (crate::feedreader::SOURCE_NAME, &src.feed_name),
        (crate::feedreader::SOURCE_LINK, &src.link),
    ] {
        if !value.is_empty() {
            data.annotations().set_field(&draft, key, value).await?;
        }
    }
    Ok(Json(DocCreated { doc_id: hex::encode(draft), version: String::new() }))
}

async fn docs_create_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<DocCreate>,
) -> Result<Json<DocCreated>, AppError> {
    let format = parse_format(&req.format)?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let (doc_id, version) =
        data.documents().create(&req.title, req.body.as_bytes(), format).await?;
    crate::made_with::mark(&session, &data, &doc_id).await?;
    Ok(Json(DocCreated { doc_id: hex::encode(doc_id), version: hex::encode(version) }))
}

#[derive(Deserialize)]
struct DocSave {
    title: String,
    body: String,
    /// The version hash(es) this save was edited from - the current head for an ordinary save.
    parents: Vec<String>,
    /// The document's format, carried unchanged from create; defaults to plaintext.
    format: Option<String>,
}

#[derive(Serialize)]
struct DocSaved {
    version: String,
}

/// Save one version of a document. The client asserts `parents`; the materializer detects the
/// consequences (fast-forward or divergence) - it never resolves them by clock.
async fn docs_save_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    Json(req): Json<DocSave>,
) -> Result<Json<DocSaved>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let format = parse_format(&req.format)?;
    let parents = req
        .parents
        .iter()
        .map(|p| hex_fixed::<32>(p, "parent version hash"))
        .collect::<Result<Vec<_>, _>>()?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let version = data
        .documents()
        .save(crate::record::documents::Save {
            doc_id,
            parents,
            title: req.title,
            body: req.body.into_bytes(),
            format,
            media: None,
            refs: Vec::new(), // derived in Store::save, never client-asserted
        })
        .await?;
    crate::made_with::mark(&session, &data, &doc_id).await?;
    Ok(Json(DocSaved { version: hex::encode(version) }))
}

#[derive(Deserialize)]
struct DocRelabel {
    from: String,
    to: String,
}

#[derive(Serialize)]
struct DocRelabeled {
    changed: usize,
}

/// POST `.../docs/{doc_id}/relabel {from, to}` - the note was retitled, and its title has settled:
/// the links to it that wore the old title take the new one (store `relabel_links`), and the
/// answer is how many notes that changed. Asked by the editor when the title box lets go, never
/// per keystroke - each step of the typing would be an edit to every linking note.
async fn docs_relabel_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    Json(req): Json<DocRelabel>,
) -> Result<Json<DocRelabeled>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let held = crate::fold::hold(&root);
    let changed = data.documents().relabel_links(&doc_id, &req.from, &req.to).await?;
    drop(held);
    Ok(Json(DocRelabeled { changed }))
}

#[derive(Deserialize)]
struct DocRetitle {
    title: String,
}

/// Rename a document without touching its words or media: a new version reusing the display
/// head's content blobs. The upload modal's post-processing rename lands here (the JSON save
/// route writes a text body and would clobber a media document).
async fn docs_retitle_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    Json(req): Json<DocRetitle>,
) -> Result<Json<DocSaved>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let was = data.documents().head(&doc_id).await?.map(|h| h.title).unwrap_or_default();
    let version = data.documents().retitle(&doc_id, &req.title).await?;
    crate::made_with::mark(&session, &data, &doc_id).await?;
    // A rename here is said once, not typed into a saving box: the links wearing the old title
    // follow it now (store `relabel_links`; the editors ask on letting go of theirs).
    if !was.trim().is_empty() && was.trim() != req.title.trim() && !req.title.trim().is_empty() {
        let held = crate::fold::hold(&root);
        data.documents().relabel_links(&doc_id, &was, &req.title).await?;
        drop(held);
    }
    Ok(Json(DocSaved { version: hex::encode(version) }))
}

#[derive(Deserialize)]
struct ThumbFrom {
    from_doc: String,
}

/// A media document's thumbnail, chosen: `{"from_doc": id}` lends it that document's own
/// thumbnail (a picture's, named as it is); any other body is a picture, crushed to one.
async fn docs_set_thumb_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Result<Json<DocSaved>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let json = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let version = if json {
        let req: ThumbFrom = serde_json::from_slice(&body).map_err(|e| {
            AppError::BadRequest(crate::msg!(
                "identity.routes.that-isnt-a-thumbnail-choice",
                "that isn't a thumbnail choice: {e}",
                e = e
            ))
        })?;
        let from = hex_fixed::<16>(&req.from_doc, "doc id")?;
        data.documents().thumb_from(&doc_id, &from).await?
    } else {
        data.documents().thumb_bytes(&doc_id, body.to_vec()).await?
    };
    crate::made_with::mark(&session, &data, &doc_id).await?;
    Ok(Json(DocSaved { version: hex::encode(version) }))
}

/// Back to the thumbnail a media document was made with.
async fn docs_reset_thumb_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
) -> Result<Json<DocSaved>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let version = data.documents().thumb_reset(&doc_id).await?;
    crate::made_with::mark(&session, &data, &doc_id).await?;
    Ok(Json(DocSaved { version: hex::encode(version) }))
}

/// Delete a document: a tombstone on the doc-meta chain (an LWW set-add) that hides it from
/// every list and search. The version chain is untouched - a `restore` would bring it back with
/// its history - so this is reversible-by-design, not an erasure (Immutable Chains ≠ Immutable
/// Content). Idempotent: deleting an already-deleted doc is a no-op re-add.
///
/// **It does NOT touch anything published** (settled 2026-08-11). A note and its post are two
/// documents - publishing MINTS a public artifact beside the note rather than flipping the note
/// public (Copy, Don't Flip), and the note only remembers which post is its own through the
/// `published_as` annotation. Deleting the note is housekeeping in your own drawer; recalling
/// something you published is a separate, public act with its own gesture
/// (`unpublish_handler`), because it changes what other people can see.
///
/// The first cut of the tombstone work coupled them - delete the note, retract the post - and it
/// was wrong twice: as doctrine, because a crossing of the membrane must be a deliberate act
/// rather than a side effect; and in fact, because it asked `is_public` about the NOTE's id,
/// which is never on the public shelf, so the retraction it promised never fired for anybody.
async fn docs_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    if crate::builtin::get(&doc_id).is_some() {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.builtin-cant-be-deleted",
            "that picture comes with the app, so it can't be deleted"
        )));
    }
    let signed = data.documents().delete(&doc_id).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Pin a document (LWW set-add): it sorts to the top of every list until unpinned. Idempotent.
async fn pin_put_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.documents().pin(&doc_id).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Unpin a document (LWW set-remove: a pin/unpin race resolves by timestamp).
async fn pin_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.documents().unpin(&doc_id).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

// --- binary bodies (images) ---------------------------------------------------------------

#[derive(Deserialize)]
struct BinaryMeta {
    title: String,
    /// Comma-separated parent version hashes (empty for a create). No `format`: every bitmap
    /// upload is transcoded to canonical AVIF regardless of what arrived.
    #[serde(default)]
    parents: String,
}

fn parse_parents(csv: &str) -> Result<Vec<[u8; 32]>, AppError> {
    csv.split(',')
        .filter(|s| !s.is_empty())
        .map(|p| hex_fixed::<32>(p.trim(), "parent version hash"))
        .collect()
}

/// The `202` for a queued upload: the (version-less, pending) document id and the job to poll.
#[derive(Serialize)]
struct DocQueued {
    doc_id: String,
    job_id: String,
    status: &'static str,
}

/// The `200` for an upload this persona already has (plans/DEDUP.md): the same bytes uploaded
/// before, so no new document - the one it made then, by id and title. Nothing is queued.
#[derive(Serialize)]
struct DocExisting {
    doc_id: String,
    title: String,
    status: &'static str,
}

/// The answer for an upload whose bytes this persona already holds as a live document, if it does.
async fn existing_upload(
    data: &store::Store,
    bytes: &[u8],
) -> Result<Option<axum::response::Response>, AppError> {
    Ok(data.documents().already_uploaded(bytes).await?.map(|(doc_id, title)| {
        Json(DocExisting { doc_id: hex::encode(doc_id), title, status: "existing" }).into_response()
    }))
}

/// Upload a binary document (an image): metadata in the query, raw bytes in the body. The bytes
/// don't enter the record or the blob store synchronously - they're quarantined and queued for
/// transcode to AVIF. Returns `202 Accepted` with the doc_id immediately; the document has no
/// version until the worker finishes (a version-less doc_id IS the pending state), and a permanent
/// failure surfaces only in the progress view, never as a ghost document.
async fn docs_create_binary_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Query(meta): Query<BinaryMeta>,
    body: Bytes,
) -> Result<axum::response::Response, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    // An upload this persona already has is that document again, not a copy of it.
    if let Some(existing) = existing_upload(&data, &body).await? {
        return Ok(existing);
    }
    let doc_id = crate::record::documents::new_doc_id();
    let queued = queue_upload(&state, &session, &root, doc_id, &[], &meta.title, &body).await?;
    // What it was made with, as an upload link's upload says (uploadlink.rs) - an annotation,
    // which may come before the file it describes.
    crate::made_with::mark(&session, &data, &doc_id).await?;
    Ok(queued.into_response())
}

/// Upload a browser-pre-encoded video (the video-ingest intermediary): multipart part `video`
/// (AV1-in-WebM from the happy lane, or the fallback lane's APNG frames) plus optional `audio`
/// (the fallback's separate Ogg Opus - APNG can't carry sound). Metadata rides the query like
/// the plain binary route; same 202-and-queue contract. The server still validates everything -
/// a modified client could send anything - it just never has to decode a foreign codec.
async fn docs_create_video_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Query(meta): Query<BinaryMeta>,
    mut parts: axum::extract::Multipart,
) -> Result<axum::response::Response, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let mut video: Option<Bytes> = None;
    let mut audio: Option<Bytes> = None;
    while let Some(field) = parts.next_field().await.map_err(|e| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.bad-multipart-body-e",
            "bad multipart body: {e}",
            e = e
        ))
    })? {
        let name = field.name().unwrap_or("").to_string();
        let bytes = field.bytes().await.map_err(|e| {
            AppError::BadRequest(crate::msg!(
                "identity.routes.bad-multipart-part-name-e",
                "bad multipart part {name:?}: {e}",
                name = name,
                e = e
            ))
        })?;
        match name.as_str() {
            "video" => video = Some(bytes),
            "audio" => audio = Some(bytes),
            _ => {} // unknown parts are ignored, not fatal
        }
    }
    let video = video.ok_or_else(|| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.missing-video-part",
            "missing `video` part"
        ))
    })?;
    // The same intermediary again is the same video again (its print is of the `video` part, as
    // ingest's is).
    if let Some(existing) = existing_upload(&data, &video).await? {
        return Ok(existing);
    }
    let doc_id = crate::record::documents::new_doc_id();
    let job_id = state
        .ingest
        .enqueue(
            &state.node_db,
            crate::ingest::Upload {
                account: &session.account.id.to_string(),
                root: &root,
                doc_id,
                parents: &[],
                title: &meta.title,
                bytes: &video,
                audio: audio.as_deref(),
            },
        )
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(DocQueued { doc_id: hex::encode(doc_id), job_id, status: "pending" }),
    )
        .into_response())
}

#[derive(Serialize)]
struct AvatarResponse {
    doc_id: String,
}

/// Set the persona's avatar: multipart part `image`, crushed inline (the image lane is
/// quick - no queue ceremony for a thumbnail-sized public act), stored as a BORN-PUBLIC
/// media document on the POSTS lane, and pointed at by the profile's `avatar` field (a
/// register holds the pointer; the document holds the file - each doing its own job). The
/// upload IS the deliberate public act; there is no draft to cross a membrane from.
async fn set_avatar_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    mut parts: axum::extract::Multipart,
) -> Result<Json<AvatarResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let mut image: Option<Bytes> = None;
    while let Some(field) = parts.next_field().await.map_err(|e| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.bad-multipart-body-e",
            "bad multipart body: {e}",
            e = e
        ))
    })? {
        if field.name().unwrap_or("") == "image" {
            image = Some(field.bytes().await.map_err(|e| {
                AppError::BadRequest(crate::msg!(
                    "identity.routes.bad-multipart-part-image-e",
                    "bad multipart part `image`: {e}",
                    e = e
                ))
            })?);
        }
    }
    let image = image.ok_or_else(|| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.missing-image-part",
            "missing `image` part"
        ))
    })?;

    // The same laundering every upload gets - decode, re-encode, never trust the bytes.
    let bytes = image.to_vec();
    let ingested =
        crate::media::lane::crush(move || crate::media::crush_with_progress(&bytes, &|_| {}))
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("avatar crush task: {e}")))?
            .map_err(|e| {
                AppError::BadRequest(crate::msg!(
                    "identity.routes.that-doesnt-work-as-an",
                    "that doesn't work as an avatar: {e}",
                    e = e
                ))
            })?;
    if !matches!(
        ingested.format,
        crate::record::documents::Format::Avif | crate::record::documents::Format::Apng
    ) {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.an-avatar-should-be-a",
            "an avatar should be a picture, either a still image or a small animation"
        )));
    }

    let db = state.user_dbs.held(&root).await.map_err(AppError::Internal)?;
    let signer =
        super::load_signing_key(&state.node_db, &state.keystore, &session.account.id, &root)
            .await?;
    let doc_id = crate::record::documents::save_public_media(
        &db,
        &signer,
        &state.files,
        "avatar",
        ingested,
        None,
        None,
        false,
    )
    .await?;
    data.profile().set("avatar", &hex::encode(doc_id)).await?;
    Ok(Json(AvatarResponse { doc_id: hex::encode(doc_id) }))
}

/// POST - the profile's banner (Curtis, 2026-09-28): a still picture across the top of your page,
/// chosen as the avatar is and laundered as every upload is - the ordinary crush, 800px on the long
/// side, which is the page's own width and every picture's cap - kept as a born-public picture of its
/// own and named by the profile's `banner` field. Stills only.
async fn set_banner_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    mut parts: axum::extract::Multipart,
) -> Result<Json<AvatarResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let mut image: Option<Bytes> = None;
    while let Some(field) = parts.next_field().await.map_err(|e| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.bad-multipart-body-e",
            "bad multipart body: {e}",
            e = e
        ))
    })? {
        if field.name().unwrap_or("") == "image" {
            image = Some(field.bytes().await.map_err(|e| {
                AppError::BadRequest(crate::msg!(
                    "identity.routes.bad-multipart-part-image-e",
                    "bad multipart part `image`: {e}",
                    e = e
                ))
            })?);
        }
    }
    let image = image.ok_or_else(|| {
        AppError::BadRequest(crate::msg!(
            "identity.routes.missing-image-part",
            "missing `image` part"
        ))
    })?;
    let bytes = image.to_vec();
    let ingested =
        crate::media::lane::crush(move || crate::media::crush_with_progress(&bytes, &|_| {}))
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("banner crush task: {e}")))?
            .map_err(|e| {
                AppError::BadRequest(crate::msg!(
                    "identity.routes.that-doesnt-work-as-a-banner",
                    "that doesn't work as a banner: {e}",
                    e = e
                ))
            })?;
    if ingested.format != crate::record::documents::Format::Avif {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.a-banner-is-a-still-picture",
            "a banner is a still picture"
        )));
    }
    let db = state.user_dbs.held(&root).await.map_err(AppError::Internal)?;
    let signer =
        super::load_signing_key(&state.node_db, &state.keystore, &session.account.id, &root)
            .await?;
    let doc_id = crate::record::documents::save_public_media(
        &db,
        &signer,
        &state.files,
        "banner",
        ingested,
        None,
        None,
        false,
    )
    .await?;
    data.profile().set("banner", &hex::encode(doc_id)).await?;
    Ok(Json(AvatarResponse { doc_id: hex::encode(doc_id) }))
}

/// DELETE - no banner: the page goes back to its identicon, tiled.
async fn clear_banner_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    data.profile().set("banner", "").await?;
    Ok(Json(serde_json::json!({ "banner": null })))
}

/// Upload a new binary version of an existing document. Same async path; the existing doc_id and
/// asserted parents ride the queue.
async fn docs_save_binary_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    Query(meta): Query<BinaryMeta>,
    body: Bytes,
) -> Result<impl IntoResponse, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let parents = parse_parents(&meta.parents)?;
    store::open(&state, &session.account.id, &root).await?;
    queue_upload(&state, &session, &root, doc_id, &parents, &meta.title, &body).await
}

/// Queue a binary upload for ingest and answer 202 with its ticket - the one protocol
/// operation behind both binary doors (create mints a fresh id and has no parents; save
/// names an existing id and its parents; the rest is this). The ownership gate stays in
/// each door, where a reader looks for it.
async fn queue_upload(
    state: &AppState,
    session: &Session,
    root: &str,
    doc_id: [u8; 16],
    parents: &[[u8; 32]],
    title: &str,
    bytes: &Bytes,
) -> Result<(StatusCode, Json<DocQueued>), AppError> {
    let job_id = state
        .ingest
        .enqueue(
            &state.node_db,
            crate::ingest::Upload {
                account: &session.account.id.to_string(),
                root,
                doc_id,
                parents,
                title,
                bytes,
                audio: None,
            },
        )
        .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(DocQueued { doc_id: hex::encode(doc_id), job_id, status: "pending" }),
    ))
}

/// The media ingest progress view for this identity's owner: every queued upload, newest first,
/// with its status and (on failure) the tombstone message.
async fn docs_ingest_status_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<Vec<crate::ingest::JobStatus>>, AppError> {
    store::open(&state, &session.account.id, &root).await?;
    let jobs = crate::ingest::jobs_for_account(
        &state.node_db,
        &state.ingest,
        &session.account.id.to_string(),
    )
    .await?;
    Ok(Json(jobs))
}

#[derive(Deserialize)]
struct IngestRetitle {
    title: String,
}

#[derive(Serialize)]
struct IngestRetitled {
    /// False when the job was already claimed (or done, failed, or someone else's): the old
    /// title is baked into (or heading for) the version, and pretending otherwise would lie.
    applied: bool,
}

/// Rename a QUEUED upload before its transcode claims it - the upload modal's "set the file's
/// name while it processes". Owner-gated; honest about arriving too late.
async fn ingest_retitle_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, job_id)): Path<(String, String)>,
    Json(req): Json<IngestRetitle>,
) -> Result<Json<IngestRetitled>, AppError> {
    store::open(&state, &session.account.id, &root).await?;
    let applied = crate::ingest::retitle_job(
        &state.node_db,
        &session.account.id.to_string(),
        &job_id,
        &req.title,
    )
    .await?;
    Ok(Json(IngestRetitled { applied }))
}

/// Serve a document body as raw bytes (the display head) with the format's Content-Type.
///
/// A version-less doc_id may still be queued for ingest: its queue state answers as `202`
/// (transcoding) or `422` (terminally failed, with the tombstone's words) before a `404`. A
/// body whose version exists but has not reached this node is a 404.
///
/// The bytes are treated as untrusted active content and served with isolation headers -
/// `nosniff` pins the declared type, `sandbox` gives an opaque origin if navigated to -
/// because a compromised member could upload an HTML polyglot claiming an image type, and
/// the app origin holds signing authority. The fuller measure - a separate serving port and
/// `Content-Disposition` for the non-renderable - is PROJECT_PLAN's The Media-Type Admission Test.
async fn docs_body_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    Query(q): Query<BodyVersion>,
    headers: axum::http::HeaderMap,
) -> Result<Response, AppError> {
    let answer = docs_body_impl(session, state, root, doc_id, q.v, if_none_match(&headers)).await?;
    // A sound's length, and seeking, come by ranges (ranged.rs).
    Ok(crate::ranged::apply(crate::ranged::requested(&headers).as_deref(), answer).await)
}

/// `?v=<head>` on a body's address (2026-10-07): the version the asker means, as the hex of its head
/// entry - from the mirror's doc row, which carries it.
#[derive(serde::Deserialize)]
struct BodyVersion {
    v: Option<String>,
}

/// The decorative-filename twin (`…/body/{filename}`): the name is ignored entirely - it exists
/// so an embed target can carry an extension for kind-sniffing renderers. The upload flow
/// writes references in this form.
async fn docs_body_named_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id, _filename)): Path<(String, String, String)>,
    Query(q): Query<BodyVersion>,
    headers: axum::http::HeaderMap,
) -> Result<Response, AppError> {
    let answer = docs_body_impl(session, state, root, doc_id, q.v, if_none_match(&headers)).await?;
    // A sound's length, and seeking, come by ranges (ranged.rs).
    Ok(crate::ranged::apply(crate::ranged::requested(&headers).as_deref(), answer).await)
}

fn if_none_match(headers: &axum::http::HeaderMap) -> Option<String> {
    headers.get(axum::http::header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// How a private body may be kept (Curtis, 2026-10-02: clicking around his files, every one loaded
/// again, every time - the body said nothing about caching, so a browser kept nothing). The address
/// names the DOCUMENT, which can take a new version (a drawing, at every save), so it is never
/// `immutable`; the blob under it is content-addressed, so its hash is a perfect ETag. Kept by the
/// reader's browser alone (`private`: behind a session, never a CDN's) and asked about at every use
/// (`no-cache`): an unchanged file costs a 304 - no blob read, no decryption, no bytes.
const PRIVATE_BODY_CACHE: &str = "private, no-cache";

/// How a private body asked for BY VERSION may be kept (2026-10-07): `?v=` named the head this
/// answer is, so the address is one version's forever and a browser never asks again - the
/// revalidation the plain address pays costs the whole store open (ownership, keys, epochs, the
/// fold's catch-up) before its ETag can be compared. Only when `v` is the head actually served:
/// a `v` this node doesn't hold yet gets the plain answer, never an old body kept under a new name.
const PRIVATE_VERSION_CACHE: &str = "private, max-age=31536000, immutable";

async fn docs_body_impl(
    session: Session,
    state: AppState,
    root: String,
    doc_id: String,
    version: Option<String>,
    if_none_match: Option<String>,
) -> Result<Response, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    // The short way (crate::revalidate, 2026-10-07): a browser asking whether its copy is still
    // good, about a document whose tag is kept and that nothing has moved under, for an owner
    // already known - answered from memory, before the store is opened at all.
    if let Some(inm) = if_none_match.as_deref() {
        if store::known_owner(&state, &session.account.id, &root) {
            if let Some(tag) = crate::revalidate::kept(&root, &doc_id) {
                let etag = format!("\"{}\"", hex::encode(tag.file_hash));
                if crate::idface::etag_matches(inm, &etag) {
                    let cache = if version.as_deref() == Some(hex::encode(tag.head).as_str()) {
                        PRIVATE_VERSION_CACHE
                    } else {
                        PRIVATE_BODY_CACHE
                    };
                    return Ok((
                        StatusCode::NOT_MODIFIED,
                        [(ETAG, etag.as_str()), (CACHE_CONTROL, cache)],
                    )
                        .into_response());
                }
            }
        }
    }
    let stamp = crate::revalidate::stamp(&root, &doc_id);
    let data = store::open(&state, &session.account.id, &root).await?;
    if let Some(b) = crate::builtin::get(&doc_id) {
        return Ok(builtin_bytes(b));
    }
    // The display head's row (`Documents::head`) - its format and its blob - and never the
    // version history: a 304 is one memo read. Version-less: not a real document (yet, or
    // ever) - the ingest queue explains why.
    let Some(head) = data.documents().head(&doc_id).await? else {
        return version_less_body_status(&state, &session.account.id.to_string(), doc_id).await;
    };
    let format = crate::record::documents::Format::from_wire(head.format);
    // Folded and read: kept for the next revalidation, unless a fold rewrote it meanwhile.
    crate::revalidate::keep(
        &root,
        &doc_id,
        stamp,
        crate::revalidate::BodyTag { head: head.head, file_hash: head.file_hash },
    );
    let etag = format!("\"{}\"", hex::encode(head.file_hash));
    let cache = if version.as_deref() == Some(hex::encode(head.head).as_str()) {
        PRIVATE_VERSION_CACHE
    } else {
        PRIVATE_BODY_CACHE
    };
    if if_none_match.as_deref().is_some_and(|inm| crate::idface::etag_matches(inm, &etag)) {
        return Ok((StatusCode::NOT_MODIFIED, [(ETAG, etag.as_str()), (CACHE_CONTROL, cache)])
            .into_response());
    }
    let bytes = data.documents().blob(head.file_hash).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "identity.routes.body-not-on-this-node",
            "body not on this node yet"
        ))
    })?;
    Ok((
        [
            (CONTENT_TYPE, format.mime()),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (CONTENT_SECURITY_POLICY, "sandbox"),
            (CACHE_CONTROL, cache),
            (ETAG, etag.as_str()),
        ],
        bytes,
    )
        .into_response())
}

/// Explain a version-less doc_id from the ingest queue: `202` still processing, `422` + tombstone
/// on a terminal failure, `404` when this account never queued it (or any other state).
async fn version_less_body_status(
    state: &AppState,
    account: &str,
    doc_id: [u8; 16],
) -> Result<Response, AppError> {
    match crate::ingest::latest_job_for_doc(&state.node_db, account, &hex::encode(doc_id)).await? {
        Some((status, _)) if status == "pending" || status == "processing" => {
            Ok((StatusCode::ACCEPTED, "still processing").into_response())
        }
        Some((status, error)) if status == "failed" => Err(AppError::Unprocessable(match error {
            // The tombstone passes through VERBATIM - it is already a whole sentence written for
            // the reader (ingest.rs), and this endpoint's contract is that its message IS the
            // queue's `error`, pinned by integration/test/docs.cjs. Hence a message that is
            // nothing but its hole: framing it ("upload could not be processed: {reason}") reads
            // as a stutter in front of a sentence that already explains itself, and breaks that
            // equality. The words themselves are not translatable from here; they are stored
            // prose, and making stored prose translatable is a data-format question.
            Some(reason) => {
                crate::msg!("identity.routes.upload-tombstone", "{reason}", reason = reason)
            }
            None => crate::msg!(
                "identity.routes.upload-could-not-be-processed",
                "upload could not be processed"
            ),
        })),
        // A 'done' job always has its version (so it's in the view above, not here); anything else,
        // or no job at all, is genuinely not found.
        _ => Err(AppError::NotFound(crate::msg!(
            "identity.routes.document-not-found",
            "document not found"
        ))),
    }
}

/// Serve a media document's thumbnail (the display head's small AVIF), for gallery/list views
/// that shouldn't pull full-size bodies. Same isolation as the body handler. `404` for a text
/// document (no thumbnail), a version-less/pending doc, or a thumb not yet fetched to this node.
async fn docs_thumb_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    Query(q): Query<BodyVersion>,
    headers: axum::http::HeaderMap,
) -> Result<Response, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    if let Some(b) = crate::builtin::get(&doc_id) {
        return Ok(builtin_bytes(b));
    }
    let doc = data.documents().one(&doc_id).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!("identity.routes.document-not-found", "document not found"))
    })?;
    let head = doc.display_head().ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "identity.routes.document-has-no-readable-head-2",
            "document has no readable head"
        ))
    })?;
    let thumb_hash = head.header.thumb_hash.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "identity.routes.document-has-no-thumbnail",
            "document has no thumbnail"
        ))
    })?;
    // Kept as a body is (POLISH_AUDIT, 2026-12-19): for good only when `?v=` names the head
    // served - the image picker asks so, and a list of fifty media rows then costs fifty requests
    // once - and otherwise asked about at every use, by the thumbnail's own hash. It was kept for
    // a year whatever was asked, so hrseAmp's cover (player.js `soundThumb`, no `v`) showed the
    // old picture for a year after "choose thumbnail".
    let etag = format!("\"{}\"", hex::encode(thumb_hash));
    let cache = if q.v.as_deref() == Some(hex::encode(head.hash).as_str()) {
        PRIVATE_VERSION_CACHE
    } else {
        PRIVATE_BODY_CACHE
    };
    if if_none_match(&headers).is_some_and(|inm| crate::idface::etag_matches(&inm, &etag)) {
        return Ok((StatusCode::NOT_MODIFIED, [(ETAG, etag.as_str()), (CACHE_CONTROL, cache)])
            .into_response());
    }
    let bytes = data.documents().blob(thumb_hash).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "identity.routes.thumbnail-not-on-this-node",
            "thumbnail not on this node yet"
        ))
    })?;
    Ok((
        [
            (CONTENT_TYPE, crate::record::documents::Format::Avif.mime()),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (CONTENT_SECURITY_POLICY, "sandbox"),
            (ETAG, etag.as_str()),
            (CACHE_CONTROL, cache),
        ],
        bytes,
    )
        .into_response())
}

/// The most thumbnails one `/docs/thumbs` asks for: some 5KB each, so a full batch is half a
/// megabyte.
const THUMBS_MAX: usize = 100;

#[derive(Deserialize)]
struct ThumbsRequest {
    ids: Vec<String>,
}

#[derive(Serialize)]
struct ThumbsResponse {
    thumbs: Vec<ThumbOut>,
    /// The ids asked for that have no thumbnail here: no such document, a text one, or a thumb not
    /// on this node yet - the last may arrive, so a reader asks again later rather than keep the
    /// absence.
    missing: Vec<String>,
}

#[derive(Serialize)]
struct ThumbOut {
    doc_id: String,
    /// The bytes' MIME type: AVIF, or PNG for a built-in.
    #[serde(rename = "type")]
    mime: &'static str,
    /// The bytes, base64 - so the page can show them as a `data:` URL, and keep that, as it is.
    data: String,
}

/// Serve many documents' thumbnails at once (2026-11-01: a long list of pictures, scrolled briskly,
/// out-asked a browser's six connections to a host at a request per tile - black squares filling
/// in behind the scroll). The same thumbnails as `/thumb`, the same isolation, in one round trip:
/// each the display head's, or a built-in's picture; ids with none are `missing`. Not
/// HTTP-cacheable (a batch is never asked for twice) - the page keeps what it gets.
async fn docs_thumbs_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<ThumbsRequest>,
) -> Result<Json<ThumbsResponse>, AppError> {
    use base64::Engine;
    if req.ids.len() > THUMBS_MAX {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.too-many-thumbnails",
            "at most {max} thumbnails at once",
            max = THUMBS_MAX
        )));
    }
    let mut asked = Vec::with_capacity(req.ids.len());
    for id in &req.ids {
        asked.push(hex_fixed::<16>(id, "doc id")?);
    }
    let data = store::open(&state, &session.account.id, &root).await?;
    let stored: std::collections::BTreeSet<[u8; 16]> =
        asked.iter().filter(|id| crate::builtin::get(id).is_none()).copied().collect();
    let view = data.documents().some(&stored).await?;
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut out = ThumbsResponse { thumbs: Vec::new(), missing: Vec::new() };
    for id in &asked {
        let doc_id = hex::encode(id);
        if let Some(b) = crate::builtin::get(id) {
            out.thumbs.push(ThumbOut { doc_id, mime: "image/png", data: b64(b.bytes) });
            continue;
        }
        let hash =
            view.docs.get(id).and_then(|d| d.display_head()).and_then(|h| h.header.thumb_hash);
        let bytes = match hash {
            Some(hash) => data.documents().blob(hash).await?,
            None => None,
        };
        match bytes {
            Some(bytes) => out.thumbs.push(ThumbOut {
                doc_id,
                mime: crate::record::documents::Format::Avif.mime(),
                data: b64(&bytes),
            }),
            None => out.missing.push(doc_id),
        }
    }
    Ok(Json(out))
}

/// Serve a video document's silent hover-preview clip (the display head's small AV1-in-WebM), a
/// sibling blob to the poster thumbnail. Only WebM-output video carries one, so this is `404` for
/// every other kind - an image, an audio doc, a self-animating APNG, a text note, a version-less
/// doc, or a preview not yet fetched to this node. Same isolation and headers as `/thumb`.
async fn docs_preview_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> Result<Response, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let doc = data.documents().one(&doc_id).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!("identity.routes.document-not-found", "document not found"))
    })?;
    let head = doc.display_head().ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "identity.routes.document-has-no-readable-head-2",
            "document has no readable head"
        ))
    })?;
    let preview_hash = head.header.preview_hash.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "identity.routes.document-has-no-preview-clip",
            "document has no preview clip"
        ))
    })?;
    // Kept as an unversioned body is (POLISH_AUDIT, 2026-12-19: it said nothing, so a browser
    // kept nothing and every hover fetched the clip again): asked about at every use, by the
    // clip's own hash.
    let etag = format!("\"{}\"", hex::encode(preview_hash));
    if if_none_match(&headers).is_some_and(|inm| crate::idface::etag_matches(&inm, &etag)) {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [(ETAG, etag.as_str()), (CACHE_CONTROL, PRIVATE_BODY_CACHE)],
        )
            .into_response());
    }
    let bytes = data.documents().blob(preview_hash).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "identity.routes.preview-not-on-this-node",
            "preview not on this node yet"
        ))
    })?;
    Ok((
        [
            (CONTENT_TYPE, crate::record::documents::Format::WebmAv1.mime()),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (CONTENT_SECURITY_POLICY, "sandbox"),
            (ETAG, etag.as_str()),
            (CACHE_CONTROL, PRIVATE_BODY_CACHE),
        ],
        bytes,
    )
        .into_response())
}

/// The media facts a client needs to render a document's body: the element to emit (`<img>` vs
/// `<video>` vs `<audio>` follows from `format`), its intrinsic size, its duration, and whether the
/// sibling `/thumb` and `/preview` blobs exist. `None` for a text document - it has no media.
#[derive(Serialize, Clone)]
struct MediaInfo {
    /// Intrinsic pixel width of the body (image/video); `None` for audio.
    width: Option<u32>,
    /// Intrinsic pixel height of the body (image/video); `None` for audio.
    height: Option<u32>,
    /// Playback length in milliseconds (audio/video); `None` for a still.
    duration_ms: Option<u64>,
    /// A `/thumb` blob exists: an image thumbnail, an audio waveform, or a video poster frame.
    has_thumb: bool,
    /// A `/preview` blob exists: a silent hover-preview clip (WebM-output video only).
    has_preview: bool,
    /// The bytes were an animated image before the crush (header key 18): a silent loop,
    /// which the editor spells `-loop` in its references so the renderer draws it looping.
    animation: bool,
}

impl MediaInfo {
    /// Media facts for a display head, or `None` when the head is a mergeable-text format (which
    /// has no dimensions, duration, thumbnail, or preview - it is served and rendered as text).
    fn of(head: &crate::record::documents::Version) -> Option<Self> {
        let format = crate::record::documents::Format::from_wire(head.header.format);
        // Text has no media facts, and neither does a drawing: strokes, inlined like text (DRAWING.md).
        if format.is_mergeable_text() || format == crate::record::documents::Format::Drawing {
            return None;
        }
        Some(MediaInfo {
            width: head.header.width,
            height: head.header.height,
            duration_ms: head.header.duration_ms,
            has_thumb: head.header.thumb_hash.is_some(),
            has_preview: head.header.preview_hash.is_some(),
            animation: head.header.animation,
        })
    }

    /// The same facts off a memoized `doc_heads` row (which carries the display head's fields).
    fn of_row(row: &crate::record::documents::DocHeadRow) -> Option<Self> {
        let format = crate::record::documents::Format::from_wire(row.format);
        if format.is_mergeable_text() || format == crate::record::documents::Format::Drawing {
            return None;
        }
        Some(MediaInfo {
            width: row.width,
            height: row.height,
            duration_ms: row.duration_ms,
            has_thumb: row.thumb_hash.is_some(),
            has_preview: row.preview_hash.is_some(),
            animation: row.animation,
        })
    }
}

#[derive(Serialize, Clone)]
struct DocSummary {
    doc_id: String,
    title: String,
    /// The default head's version hash - what an editor opens, and the parent of its next save.
    head: String,
    /// The stored format: "plaintext" | "marquee" | "avif" | "apng" | "webm" | "opus". Governs
    /// which renderer/element the client picks and how a divergence is presented.
    format: &'static str,
    /// Media facts for rendering this doc's body (size, duration, sibling blobs); `null` for text.
    media: Option<MediaInfo>,
    heads: usize,
    diverged: bool,
    updated_ms: i64,
    /// Claimed stamp of the earliest (parentless) version - the CREATED ordering, distinct from
    /// `updated_ms`. The Journal app stacks entries by this.
    created_ms: i64,
    /// The document's annotations, joined onto its list row at the stream boundary (they fold
    /// from a different chain than the resolution memo, so they're attached here rather than
    /// baked into `doc_heads`). Tags drive list filtering; `fields` carries `description` and
    /// any other named annotation. Empty when the doc has none.
    tags: Vec<String>,
    /// Which of `tags` the document carries for what it holds - "image", "video", "audio"
    /// (`documents::IMPLICIT_TAGS`) - rather than because anyone said so: listed in `tags` too,
    /// so every filter sees them, and here so the tag editor offers no remove on them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    implicit: Vec<&'static str>,
    /// How many words it is, when it is words (`documents::word_count`, as the search index last
    /// counted): the bulk panel sums a selection's.
    #[serde(skip_serializing_if = "Option::is_none")]
    words: Option<i64>,
    fields: std::collections::BTreeMap<String, String>,
    /// The document's bucket memberships (its projects/notebooks) - the axis the client scopes
    /// search and tag-filters to. Joined here like tags, from a separate namespace. Empty when
    /// the doc is in no bucket.
    buckets: Vec<String>,
    /// Pinned to the top of the list (a doc-meta roster flag). Sorting is the client's; the
    /// server only reports the fact.
    pinned: bool,
    /// One of the app's own pictures (`builtin.rs`): nobody's to delete, retitle or edit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    builtin: bool,
}

#[derive(Serialize)]
struct DocListResponse {
    docs: Vec<DocSummary>,
    undecryptable: usize,
}

/// One list entry off a memoized `doc_heads` row, with its annotations joined in from the
/// doc-meta view (keyed by doc_id hex). The resolution facts come from `doc_heads`; the tags
/// and fields come from the separate annotation chain - assembled here so the mirror's docs
/// row is everything the list needs to show and filter a document.
fn summarize(
    row: crate::record::documents::DocHeadRow,
    annots: &std::collections::BTreeMap<String, crate::record::store::AnnotationRow>,
    buckets: &std::collections::BTreeMap<String, Vec<String>>,
    pinned: &std::collections::BTreeSet<[u8; 16]>,
    implicit: &std::collections::BTreeMap<[u8; 16], crate::record::documents::Implicit>,
) -> DocSummary {
    let is_pinned = pinned.contains(&row.doc_id);
    let crate::record::documents::Implicit { tags: implicit, words } =
        implicit.get(&row.doc_id).cloned().unwrap_or_default();
    let doc_id = hex::encode(row.doc_id);
    let (mut tags, fields) =
        annots.get(&doc_id).map(|a| (a.tags.clone(), a.fields.clone())).unwrap_or_default();
    tags.extend(
        implicit
            .iter()
            .filter(|t| !tags.iter().any(|o| o == *t))
            .map(|t| t.to_string())
            .collect::<Vec<_>>(),
    );
    let buckets = buckets.get(&doc_id).cloned().unwrap_or_default();
    DocSummary {
        media: MediaInfo::of_row(&row),
        title: row.title,
        head: hex::encode(row.head),
        format: crate::record::documents::Format::from_wire(row.format).as_str(),
        heads: row.logical_heads,
        diverged: row.diverged,
        updated_ms: row.head_ms,
        created_ms: row.genesis_ms,
        doc_id,
        tags,
        implicit,
        words,
        fields,
        buckets,
        pinned: is_pinned,
        builtin: false,
    }
}

/// The app's own pictures as list rows (`builtin.rs`), joined like any document's: a persona may
/// tag, pin or file one in a notebook, on top of the folder tags it comes with. A persona's own
/// copy of a built-in (filed the first time they used it) shares its id and stands behind it -
/// the built-in row is the one the list shows.
fn with_builtins(
    mut docs: Vec<DocSummary>,
    annots: &std::collections::BTreeMap<String, crate::record::store::AnnotationRow>,
    buckets: &std::collections::BTreeMap<String, Vec<String>>,
    pinned: &std::collections::BTreeSet<[u8; 16]>,
) -> Vec<DocSummary> {
    docs.retain(|d| {
        hex_fixed::<16>(&d.doc_id, "doc id").ok().and_then(|id| crate::builtin::get(&id)).is_none()
    });
    docs.extend(crate::builtin::all().iter().map(|b| builtin_row(b, annots, buckets, pinned)));
    docs
}

fn builtin_row(
    b: &crate::builtin::BuiltIn,
    annots: &std::collections::BTreeMap<String, crate::record::store::AnnotationRow>,
    buckets: &std::collections::BTreeMap<String, Vec<String>>,
    pinned: &std::collections::BTreeSet<[u8; 16]>,
) -> DocSummary {
    let doc_id = hex::encode(b.id);
    let (own_tags, fields) =
        annots.get(&doc_id).map(|a| (a.tags.clone(), a.fields.clone())).unwrap_or_default();
    let mut tags = b.tags.clone();
    tags.extend(own_tags.into_iter().filter(|t| !b.tags.contains(t)));
    // A built-in is a picture like any other (`documents::media_tag`).
    let implicit = crate::record::documents::media_tag(
        crate::record::documents::Format::Apng.to_wire(),
        b.animation,
    )
    .into_iter()
    .collect::<Vec<_>>();
    tags.extend(
        implicit
            .iter()
            .filter(|t| !tags.iter().any(|o| o == *t))
            .map(|t| t.to_string())
            .collect::<Vec<_>>(),
    );
    DocSummary {
        title: b.title.clone(),
        head: hex::encode(b.head),
        format: crate::record::documents::Format::Apng.as_str(),
        media: Some(builtin_media(b)),
        heads: 1,
        diverged: false,
        // Undated: they sort beneath everything a persona made themselves.
        updated_ms: 0,
        created_ms: 0,
        tags,
        implicit,
        words: None,
        fields,
        buckets: buckets.get(&doc_id).cloned().unwrap_or_default(),
        pinned: pinned.contains(&b.id),
        builtin: true,
        doc_id,
    }
}

fn builtin_media(b: &crate::builtin::BuiltIn) -> MediaInfo {
    MediaInfo {
        width: Some(b.width),
        height: Some(b.height),
        duration_ms: None,
        has_thumb: true,
        has_preview: false,
        animation: b.animation,
    }
}

/// Serve a built-in's PNG - the body and the thumb alike (they are small, and already a picture).
fn builtin_bytes(b: &crate::builtin::BuiltIn) -> Response {
    (
        [
            (CONTENT_TYPE, "image/png"),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (CONTENT_SECURITY_POLICY, "sandbox"),
        ],
        b.bytes,
    )
        .into_response()
}

/// The doc-meta annotations for every document, keyed by doc_id hex - the join input for
/// `summarize`, read once per list/stream build.
async fn annotation_map(
    data: &store::Store,
) -> Result<std::collections::BTreeMap<String, crate::record::store::AnnotationRow>, AppError> {
    Ok(data.annotations().all().await?.into_iter().map(|a| (a.doc_id.clone(), a)).collect())
}

/// Each document's bucket memberships, keyed by doc_id hex - the other `summarize` join input.
async fn bucket_map(
    data: &store::Store,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, AppError> {
    Ok(data
        .buckets()
        .all()
        .await?
        .into_iter()
        .map(|(doc_id, names)| (hex::encode(doc_id), names))
        .collect())
}

/// Every document, newest first: the note list. Reads the memoized `doc_heads` rows (one query
/// after catch-up) instead of folding the full view; the response shape is unchanged.
async fn docs_list_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<DocListResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let (rows, undecryptable) = data.documents().summaries().await?;
    let annots = annotation_map(&data).await?;
    let buckets = bucket_map(&data).await?;
    let pinned = data.documents().pinned().await?;
    let implicit = data.documents().implicit_tags().await?;
    let docs =
        rows.into_iter().map(|r| summarize(r, &annots, &buckets, &pinned, &implicit)).collect();
    Ok(Json(DocListResponse {
        docs: with_builtins(docs, &annots, &buckets, &pinned),
        undecryptable,
    }))
}

#[derive(Serialize)]
struct DocHead {
    version: String,
    title: String,
    timestamp_ms: i64,
    /// Absent when this node can't produce the body (not fetched yet, or outside our key era).
    body: Option<String>,
}

#[derive(Serialize)]
struct DocDetail {
    doc_id: String,
    diverged: bool,
    /// The stored format: "plaintext" | "marquee" | "avif" | "apng" | "webm" | "opus" - which
    /// renderer/element the client uses, and the shape of any conflict.
    format: &'static str,
    /// Media facts for rendering this doc's body (size, duration, sibling blobs); `null` for text.
    media: Option<MediaInfo>,
    /// The document's current title after field-wise resolution (a rename on one side wins).
    title: String,
    /// The synthesized current text - what an editor opens: one head verbatim ("single"), a
    /// clean three-way merge ("merged"), or the conflict inline, git-style with device labels
    /// ("conflict"). Null only when needed bodies aren't on this node yet.
    body: Option<String>,
    resolution: &'static str,
    /// Every *logical* head, bodies included - divergence means more than one, all kept, all
    /// shown (never-lose-words is a UI obligation too). Heads that carry no distinct words
    /// (identical twins, ancestor echoes) are folded at read time and don't appear here.
    heads: Vec<DocHead>,
    /// What the next save must list as `parents`: ALL the DAG's true heads, folded ones
    /// included, so the fork heals through an ordinary write.
    save_parents: Vec<String>,
    /// One of the app's own pictures (`builtin.rs`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    builtin: bool,
    /// Deleted: off every list, still whole on its chain - so still readable here, but the
    /// document's own address says "that isn't here" for it (2026-10-03), as it does for a 404.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    deleted: bool,
}

/// One document: all its heads, with bodies.
async fn docs_get_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
) -> Result<Json<DocDetail>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    if let Some(b) = crate::builtin::get(&doc_id) {
        return Ok(Json(DocDetail {
            doc_id: hex::encode(doc_id),
            diverged: false,
            format: crate::record::documents::Format::Apng.as_str(),
            media: Some(builtin_media(b)),
            title: b.title.clone(),
            body: None,
            resolution: "single",
            heads: vec![DocHead {
                version: hex::encode(b.head),
                title: b.title.clone(),
                timestamp_ms: 0,
                body: None,
            }],
            save_parents: Vec::new(),
            builtin: true,
            deleted: false,
        }));
    }
    // The current head alone when the memo vouches for it (one logical head, true heads known):
    // an editor's load no longer rebuilds the document's whole history (2026-10-03). Otherwise,
    // and always for a diverged document, the whole way.
    let doc = match data.documents().current(&doc_id).await? {
        Some(doc) => doc,
        None => data.documents().one(&doc_id).await?.ok_or_else(|| {
            AppError::NotFound(crate::msg!(
                "identity.routes.document-not-found",
                "document not found"
            ))
        })?,
    };

    // Media facts for the display head. Its presence also decides body inlining: a media body is
    // opaque bytes served via `/body`, never UTF-8-mangled into this JSON (a webp is not a string).
    let media = doc.display_head().and_then(MediaInfo::of);
    let inline_bodies = media.is_none();

    let mut heads = Vec::new();
    for h in &doc.logical_heads {
        let Some(version) = doc.versions.get(h) else {
            continue;
        };
        let body = if inline_bodies {
            data.documents().body(version).await?.map(|b| String::from_utf8_lossy(&b).into_owned())
        } else {
            None
        };
        heads.push(DocHead {
            version: hex::encode(version.hash),
            title: version.header.title.clone(),
            timestamp_ms: version.timestamp_ms,
            body,
        });
    }
    heads.sort_by(|a, b| (b.timestamp_ms, &b.version).cmp(&(a.timestamp_ms, &a.version)));
    let mut save_parents: Vec<String> = doc.heads.iter().map(hex::encode).collect();
    save_parents.sort();

    let resolved = data.documents().resolved(&doc).await?;
    let format = doc
        .display_head()
        .map(|v| crate::record::documents::Format::from_wire(v.header.format).as_str())
        .unwrap_or("plaintext");
    Ok(Json(DocDetail {
        doc_id: hex::encode(doc_id),
        diverged: doc.diverged(),
        format,
        media,
        title: resolved.title,
        body: resolved.body,
        resolution: match resolved.resolution {
            crate::record::documents::Resolution::Single => "single",
            crate::record::documents::Resolution::Merged => "merged",
            crate::record::documents::Resolution::Conflict => "conflict",
        },
        heads,
        save_parents,
        builtin: false,
        deleted: data.documents().deleted().await?.contains(&doc_id),
    }))
}

// ---------------------------------------------------------------------------------------------
// Annotations: private facts about documents - per-doc fields (LWW registers) and tags (LWW
// set-elements) on the doc-meta chain. The store's Annotations handle owns the semantics (the
// per-doc collection convention, the value cap); these routes are plumbing.

#[derive(Serialize)]
struct AnnotationsResponse {
    /// Every set field, merged (cleared/empty fields absent).
    fields: std::collections::BTreeMap<String, String>,
    /// Every present tag, sorted.
    tags: Vec<String>,
}

/// One document's annotations: fields and tags in one response.
async fn annotations_get_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
) -> Result<Json<AnnotationsResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let fields = data.annotations().fields(&doc_id).await?;
    let tags = data.annotations().tags(&doc_id).await?;
    Ok(Json(AnnotationsResponse { fields, tags }))
}

#[derive(Deserialize)]
struct AnnotationFieldPut {
    value: String,
}

/// Set one annotation field (LWW per field). The handle enforces the value cap; past it, the
/// refusal (400) says the description should become a document.
async fn annotation_field_put_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id, field)): Path<(String, String, String)>,
    Json(req): Json<AnnotationFieldPut>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.annotations().set_field(&doc_id, &field, &req.value).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Clear one annotation field - itself an LWW write (absent value), so it beats older sets.
async fn annotation_field_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id, field)): Path<(String, String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.annotations().clear_field(&doc_id, &field).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Tag a document (LWW set-element add; the merge unit is the `(doc, tag)` pair).
async fn annotation_tag_put_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id, tag)): Path<(String, String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.annotations().tag(&doc_id, &tag).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Untag a document (LWW set-element remove: a tag/untag race resolves by timestamp).
async fn annotation_tag_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id, tag)): Path<(String, String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    crate::made_with::refuse_by_key(&session, &tag)?;
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.annotations().untag(&doc_id, &tag).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(Deserialize)]
struct TaggedQuery {
    /// "modified" (display head's claimed stamp, default) or "created" (genesis claimed stamp).
    order: Option<String>,
}

#[derive(Serialize)]
struct TaggedDocsResponse {
    docs: Vec<DocSummary>,
}

/// This identity's documents currently tagged `tag`, in the docs-list per-doc shape. Ordering
/// is over claimed stamps only - received_at is not replay-stable and the sync model must not
/// leak into display ordering.
async fn docs_by_tag_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, tag)): Path<(String, String)>,
    Query(query): Query<TaggedQuery>,
) -> Result<Json<TaggedDocsResponse>, AppError> {
    enum Order {
        Modified,
        Created,
    }
    let order = match query.order.as_deref() {
        None | Some("modified") => Order::Modified,
        Some("created") => Order::Created,
        Some(other) => {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.unknown-order-other-modified-created",
                "unknown order {other:?} (modified | created)",
                other = other
            )));
        }
    };
    let data = store::open(&state, &session.account.id, &root).await?;
    let mut doc_ids = data.annotations().own_docs_tagged(&tag).await?;
    // An implicit tag is nobody's statement, so no annotation index holds it: its documents are
    // the ones whose media says so.
    let implicit = data.documents().implicit_tags().await?;
    doc_ids.extend(
        implicit
            .iter()
            .filter(|(id, held)| held.tags.contains(&tag.as_str()) && !doc_ids.contains(id))
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
    );
    let mut rows = data.documents().summaries_for(&doc_ids).await?;
    rows.sort_by_key(|r| {
        (
            std::cmp::Reverse(match order {
                Order::Modified => r.head_ms,
                Order::Created => r.genesis_ms,
            }),
            r.doc_id,
        )
    });
    let annots = annotation_map(&data).await?;
    let buckets = bucket_map(&data).await?;
    let pinned = data.documents().pinned().await?;
    let docs =
        rows.into_iter().map(|r| summarize(r, &annots, &buckets, &pinned, &implicit)).collect();
    let mut docs = with_builtins(docs, &annots, &buckets, &pinned);
    docs.retain(|d| !d.builtin || d.tags.contains(&tag));
    Ok(Json(TaggedDocsResponse { docs }))
}

/// Put a document in a bucket (LWW set-element add; the merge unit is the `(doc, bucket)` pair,
/// so two devices bucketing at once union). Idempotent.
async fn bucket_put_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id, bucket)): Path<(String, String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.buckets().place(&doc_id, &bucket).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Take a document out of a bucket (LWW set-element remove; a place/remove race resolves by
/// timestamp).
async fn bucket_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id, bucket)): Path<(String, String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.buckets().remove(&doc_id, &bucket).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(Serialize)]
struct BucketRow {
    name: String,
    /// The app-type meant to open this bucket (empty if unregistered).
    app: String,
    members: usize,
}

#[derive(Serialize)]
struct BucketRosterResponse {
    buckets: Vec<BucketRow>,
}

/// Every bucket - name, its registered app-type, and this identity's member count - the
/// notebook roster. Registered-but-empty buckets are included.
async fn buckets_roster_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<BucketRosterResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let buckets = data
        .buckets()
        .roster()
        .await?
        .into_iter()
        .map(|b| BucketRow { name: b.name, app: b.app, members: b.members })
        .collect();
    Ok(Json(BucketRosterResponse { buckets }))
}

#[derive(Deserialize)]
struct BucketDefine {
    name: String,
    /// The application meant to open this bucket ("default", "feed", ...); client vocabulary.
    #[serde(default)]
    app: String,
}

/// Create/define a bucket and the app that opens it (an LWW register, `name -> app`). This is
/// how an empty bucket is born - it exists before its first document.
async fn bucket_define_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<BucketDefine>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.buckets().define(&req.name, &req.app).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

/// Forget a bucket's registry entry. Its members' tags stay; a bucket still holding documents
/// remains in the roster (without an app-type) until re-defined.
async fn bucket_undefine_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, bucket)): Path<(String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.buckets().undefine(&bucket).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(Deserialize)]
struct BucketRename {
    name: String,
}

/// A rename under way, as a poll sees it.
#[derive(Clone, Serialize)]
struct Renaming {
    status: &'static str,
    name: String,
    done: usize,
    total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Every rename under way, by `root:notebook` (Curtis, 2026-10-23: "for larger collections, is
/// going to take some time" - two appends a document, some fifteen milliseconds). Run in the
/// background, as an ePub is made (epub.rs `builds`): a closed tab can't cut it off halfway.
fn renamings() -> &'static std::sync::Mutex<std::collections::HashMap<String, Renaming>> {
    static RENAMINGS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Renaming>>,
    > = std::sync::OnceLock::new();
    RENAMINGS.get_or_init(Default::default)
}

/// POST `.../buckets/{bucket}/rename {name}` - rename a notebook (store `Buckets::rename_plan`):
/// refused at once if it would be, else its documents, its tree and its book move to the new
/// name in the background, under one fold, and the answer is `202` and how many there are to
/// move. Not while its book is rolling out - that sweep reads the old name.
async fn bucket_rename_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, bucket)): Path<(String, String)>,
    Json(req): Json<BucketRename>,
) -> Result<(StatusCode, Json<Renaming>), AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    if crate::books::rolling_out(&data, &bucket).await? {
        return Err(AppError::BadRequest(crate::msg!(
            "identity.routes.notebook-is-rolling-out",
            "its book is being published, so rename it when that's done"
        )));
    }
    let plan = data.buckets().rename_plan(&bucket, &req.name).await?;
    let job = format!("{root}:{}", plan.from);
    let started = Renaming {
        status: "renaming",
        name: plan.to.clone(),
        done: 0,
        total: plan.members.len(),
        error: None,
    };
    {
        let mut all =
            renamings().lock().map_err(|_| AppError::Internal(anyhow::anyhow!("renamings")))?;
        if all.get(&job).is_some_and(|r| r.status == "renaming") {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.notebook-is-being-renamed",
                "that notebook is being renamed already"
            )));
        }
        all.insert(job.clone(), started.clone());
    }
    tokio::spawn(async move {
        let held = crate::fold::hold(&root);
        let progress = |done: usize| {
            if let Some(r) = renamings().lock().ok().as_mut().and_then(|all| all.get_mut(&job)) {
                r.done = done;
            }
        };
        let carried = match data.buckets().rename_carry(&plan, &progress).await {
            Ok(_) => crate::books::follow_rename(&data, &plan.from, &plan.to).await,
            Err(e) => Err(e),
        };
        drop(held);
        if let Some(r) = renamings().lock().ok().as_mut().and_then(|all| all.get_mut(&job)) {
            match carried {
                Ok(()) => r.status = "done",
                Err(e) => {
                    tracing::warn!(job = %job, error = ?e, "a notebook rename stopped");
                    r.status = "failed";
                    r.error = Some(e.to_string());
                }
            }
        }
    });
    Ok((StatusCode::ACCEPTED, Json(started)))
}

/// GET `.../buckets/{bucket}/rename` - how far the notebook's rename has got. Its end - done or
/// failed - is said once, then forgotten.
async fn bucket_renaming_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, bucket)): Path<(String, String)>,
) -> Result<Json<Renaming>, AppError> {
    // The door is the persona's, as the rename's own is.
    store::open(&state, &session.account.id, &root).await?;
    let job = format!("{root}:{}", bucket.trim());
    let mut all =
        renamings().lock().map_err(|_| AppError::Internal(anyhow::anyhow!("renamings")))?;
    let Some(r) = all.get(&job).cloned() else {
        return Err(AppError::NotFound(crate::msg!(
            "identity.routes.no-rename-under-way",
            "that notebook isn't being renamed"
        )));
    };
    if r.status != "renaming" {
        all.remove(&job);
    }
    Ok(Json(r))
}

/// This identity's documents currently in `bucket`, in the docs-list per-doc shape - the app
/// view's server spine (client filtering off the mirror row is the usual path; this is the
/// direct query). Same claimed-stamp ordering as the tagged listing.
async fn docs_by_bucket_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, bucket)): Path<(String, String)>,
    Query(query): Query<TaggedQuery>,
) -> Result<Json<TaggedDocsResponse>, AppError> {
    let by_created = match query.order.as_deref() {
        None | Some("modified") => false,
        Some("created") => true,
        Some(other) => {
            return Err(AppError::BadRequest(crate::msg!(
                "identity.routes.unknown-order-other-modified-created",
                "unknown order {other:?} (modified | created)",
                other = other
            )));
        }
    };
    let data = store::open(&state, &session.account.id, &root).await?;
    let doc_ids = data.buckets().own_docs_in(&bucket).await?;
    let mut rows = data.documents().summaries_for(&doc_ids).await?;
    rows.sort_by_key(|r| {
        (std::cmp::Reverse(if by_created { r.genesis_ms } else { r.head_ms }), r.doc_id)
    });
    let annots = annotation_map(&data).await?;
    let buckets = bucket_map(&data).await?;
    let pinned = data.documents().pinned().await?;
    let implicit = data.documents().implicit_tags().await?;
    Ok(Json(TaggedDocsResponse {
        docs: rows
            .into_iter()
            .map(|r| summarize(r, &annots, &buckets, &pinned, &implicit))
            .collect(),
    }))
}

#[derive(Deserialize)]
struct TaxonomyCreate {
    title: String,
}

#[derive(Serialize)]
struct TaxonomyCreateResponse {
    taxonomy_id: String,
}

/// Create a taxonomy (an ordered list of document references - PROJECT_PLAN, Taxonomies).
/// Rename/describe afterwards ride the ordinary annotations routes: taxonomy-level facts are
/// annotations on the taxonomy's own id.
async fn taxonomy_create_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Json(req): Json<TaxonomyCreate>,
) -> Result<Json<TaxonomyCreateResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let taxonomy_id = data.taxonomies().create(&req.title).await?;
    Ok(Json(TaxonomyCreateResponse { taxonomy_id: hex::encode(taxonomy_id) }))
}

#[derive(Serialize)]
struct TaxonomyRow {
    taxonomy_id: String,
    title: String,
    members: usize,
}

#[derive(Serialize)]
struct TaxonomiesResponse {
    taxonomies: Vec<TaxonomyRow>,
}

/// Every taxonomy on the roster, title-sorted.
async fn taxonomies_list_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
) -> Result<Json<TaxonomiesResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let taxonomies = data
        .taxonomies()
        .all()
        .await?
        .into_iter()
        .map(|t| TaxonomyRow {
            taxonomy_id: hex::encode(t.taxonomy_id),
            title: t.title,
            members: t.members,
        })
        .collect();
    Ok(Json(TaxonomiesResponse { taxonomies }))
}

#[derive(Serialize)]
struct TaxonomyMemberEntry {
    root: String,
    doc_id: String,
    /// The docs-list summary for members whose documents this node holds; `null` for another
    /// identity's document (representable in the list, renderable when 4S serves it) - and for
    /// a member that is a taxonomy (see `taxonomy`).
    doc: Option<DocSummary>,
    /// Present when this member is one of the identity's own taxonomies: the tree, expanded in
    /// place (trees are composition - PROJECT_PLAN, Taxonomies).
    taxonomy: Option<TaxonomyResponse>,
}

/// One taxonomy in a tree read. `members: null` marks a stub: this taxonomy appears (again)
/// at this position - a diamond's other parent, or a merge-created cycle - and its expansion
/// lives at its first encounter. Render a stub as a link.
#[derive(Serialize)]
struct TaxonomyResponse {
    taxonomy_id: String,
    title: String,
    members: Option<Vec<TaxonomyMemberEntry>>,
}

/// One taxonomy as its expanded tree: members in list order, nested taxonomies expanded in
/// place (visited-set stubbed), every reachable own document joined against the memoized doc
/// rows in one query. A flat list is just the depth-1 case of this response.
async fn taxonomy_get_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, taxonomy_id)): Path<(String, String)>,
) -> Result<Json<TaxonomyResponse>, AppError> {
    let taxonomy_id = hex_fixed::<16>(&taxonomy_id, "taxonomy id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let own_root = crate::pubkey::decode(&root)
        .ok_or_else(|| AppError::BadRequest(crate::msg!("domains.bad-root", "bad root pubkey")))?;

    // Each step timed (Curtis, 2026-10-03: a notebook's tree read took 30-36 s on the live server,
    // and held the persona's one connection while it did - every other request queued behind it).
    let started = std::time::Instant::now();
    let lap = |since: &mut std::time::Instant| {
        let ms = since.elapsed().as_millis() as u64;
        *since = std::time::Instant::now();
        ms
    };
    let mut at = std::time::Instant::now();
    // The tree, and its documents' annotations, buckets and pins, from one read of the doc-meta
    // view (2026-10-13: each was a catch-up and a read of its own, the annotations and buckets
    // every document's in the persona).
    let meta = data.doc_meta().await?;
    let tree = meta.tree(&taxonomy_id);
    let tree_ms = lap(&mut at);

    // One summaries query for every own document in the whole tree.
    let mut own_ids = Vec::new();
    collect_doc_ids(&tree, &own_root, &mut own_ids);
    let annots = meta.annotations_of(&own_ids).into_iter().map(|a| (a.doc_id.clone(), a)).collect();
    let annots_ms = lap(&mut at);
    let buckets = meta
        .buckets_of(&own_ids)
        .into_iter()
        .map(|(doc_id, names)| (hex::encode(doc_id), names))
        .collect();
    let buckets_ms = lap(&mut at);
    let pinned = meta.pinned();
    drop(meta);
    let pinned_ms = lap(&mut at);
    let implicit = data.documents().implicit_tags_as_indexed().await?;
    let implicit_ms = lap(&mut at);
    let summaries = data.documents().summaries_for(&own_ids).await?;
    let summaries_ms = lap(&mut at);
    let rows: std::collections::BTreeMap<[u8; 16], DocSummary> = summaries
        .into_iter()
        .map(|r| (r.doc_id, summarize(r, &annots, &buckets, &pinned, &implicit)))
        .collect();
    let rendered = render_tree(tree, &rows);
    tracing::info!(
        docs = own_ids.len(),
        total_ms = started.elapsed().as_millis() as u64,
        tree_ms,
        annots_ms,
        buckets_ms,
        pinned_ms,
        implicit_ms,
        summaries_ms,
        render_ms = lap(&mut at),
        "taxonomy tree steps"
    );
    Ok(Json(rendered))
}

/// Every own-root, non-taxonomy member id in the tree - the ids `doc_heads` can answer for.
fn collect_doc_ids(
    node: &crate::record::store::TaxonomyNode,
    own_root: &[u8; 32],
    out: &mut Vec<[u8; 16]>,
) {
    for m in node.members.iter().flatten() {
        match &m.taxonomy {
            Some(nested) => collect_doc_ids(nested, own_root, out),
            None if m.root == *own_root => out.push(m.doc_id),
            None => {}
        }
    }
}

fn render_tree(
    node: crate::record::store::TaxonomyNode,
    rows: &std::collections::BTreeMap<[u8; 16], DocSummary>,
) -> TaxonomyResponse {
    TaxonomyResponse {
        taxonomy_id: hex::encode(node.taxonomy_id),
        title: node.title,
        members: node.members.map(|members| {
            members
                .into_iter()
                .map(|m| TaxonomyMemberEntry {
                    root: hex::encode(m.root),
                    doc_id: hex::encode(m.doc_id),
                    doc: match m.taxonomy {
                        Some(_) => None,
                        // get, not remove: composition allows the same document in two
                        // sections, and both occurrences deserve their summary.
                        None => rows.get(&m.doc_id).cloned(),
                    },
                    taxonomy: m.taxonomy.map(|t| render_tree(t, rows)),
                })
                .collect()
        }),
    }
}

/// Delete a taxonomy: one roster remove; the member facts stay on the chain unsurfaced.
async fn taxonomy_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, taxonomy_id)): Path<(String, String)>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let taxonomy_id = hex_fixed::<16>(&taxonomy_id, "taxonomy id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.taxonomies().delete(&taxonomy_id).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(Deserialize)]
struct TaxonomyPlace {
    /// Position to arrive at, counted without the member itself (drag-and-drop semantics);
    /// absent or out-of-range appends.
    index: Option<usize>,
    /// The member document's identity; absent means the caller's own (the common case).
    member_root: Option<String>,
}

/// Place a document in the list at an index - add and move are the same operation (a set
/// re-add updates the rank under the same LWW stamp).
async fn taxonomy_member_put_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, taxonomy_id, doc_id)): Path<(String, String, String)>,
    Json(req): Json<TaxonomyPlace>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let taxonomy_id = hex_fixed::<16>(&taxonomy_id, "taxonomy id")?;
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let member_root = match &req.member_root {
        Some(hex) => crate::pubkey::decode(hex).ok_or_else(|| {
            AppError::BadRequest(crate::msg!(
                "identity.routes.bad-member-root-pubkey",
                "bad member root pubkey"
            ))
        })?,
        None => crate::pubkey::decode(&root).ok_or_else(|| {
            AppError::BadRequest(crate::msg!("domains.bad-root", "bad root pubkey"))
        })?,
    };
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.taxonomies().place(&taxonomy_id, &member_root, &doc_id, req.index).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(Deserialize)]
struct TaxonomyMemberQuery {
    /// The member document's identity; absent means the caller's own (mirrors the PUT body).
    member_root: Option<String>,
}

/// Remove a member from the list.
async fn taxonomy_member_delete_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, taxonomy_id, doc_id)): Path<(String, String, String)>,
    Query(query): Query<TaxonomyMemberQuery>,
) -> Result<Json<PrivateWriteResponse>, AppError> {
    let taxonomy_id = hex_fixed::<16>(&taxonomy_id, "taxonomy id")?;
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let member_root = match &query.member_root {
        Some(hex) => crate::pubkey::decode(hex).ok_or_else(|| {
            AppError::BadRequest(crate::msg!(
                "identity.routes.bad-member-root-pubkey",
                "bad member root pubkey"
            ))
        })?,
        None => crate::pubkey::decode(&root).ok_or_else(|| {
            AppError::BadRequest(crate::msg!("domains.bad-root", "bad root pubkey"))
        })?,
    };
    let data = store::open(&state, &session.account.id, &root).await?;
    let signed = data.taxonomies().remove(&taxonomy_id, &member_root, &doc_id).await?;
    Ok(Json(PrivateWriteResponse {
        seq: signed.entry().seq,
        entry_hash: hex::encode(signed.hash()),
    }))
}

#[derive(Serialize)]
struct PrivateSetListResponse {
    elements: Vec<private::SetElement>,
    undecryptable: u64,
}

/// The present elements of one private set.
async fn private_set_list_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, collection)): Path<(String, String)>,
) -> Result<Json<PrivateSetListResponse>, AppError> {
    let data = store::open(&state, &session.account.id, &root).await?;
    let (elements, undecryptable) = data.private_set(&collection).elements().await?;
    Ok(Json(PrivateSetListResponse { elements, undecryptable }))
}

// ---------------------------------------------------------------------------------------------
// TEMPORARY: the document-history debug dump. Everything the merge machinery sees, as JSON a
// human can paste into a bug report: every version (parents, author + device name, stamps,
// fingerprints, full body text), the head bookkeeping, fork points between logical heads, and
// what resolve() synthesizes right now on THIS node. Owner-gated; remove when the thorny-merge
// era ends.

#[derive(Serialize)]
struct DebugVersion {
    hash: String,
    parents: Vec<String>,
    author: String,
    author_name: Option<String>,
    timestamp_ms: i64,
    timestamp_utc: String,
    title: String,
    format: &'static str,
    body_hash: String,
    body: Option<String>,
    is_head: bool,
    is_logical_head: bool,
}

#[derive(Serialize)]
struct DebugDump {
    node_name: String,
    doc_id: String,
    heads: Vec<String>,
    logical_heads: Vec<String>,
    display_head: Option<String>,
    fork_points_of_logical_heads: Vec<String>,
    resolution: &'static str,
    resolved_body: Option<String>,
    versions: Vec<DebugVersion>,
}

async fn docs_debug_handler(
    session: Session,
    State(state): State<AppState>,
    Path((root, doc_id)): Path<(String, String)>,
) -> Result<Json<DebugDump>, AppError> {
    let doc_id = hex_fixed::<16>(&doc_id, "doc id")?;
    let data = store::open(&state, &session.account.id, &root).await?;
    let doc = data.documents().one(&doc_id).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!("identity.routes.document-not-found", "document not found"))
    })?;
    let names = data.devices().all().await.unwrap_or_default();

    let mut versions = Vec::new();
    for v in doc.versions.values() {
        let body = data
            .documents()
            .body(v)
            .await
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).into_owned());
        versions.push(DebugVersion {
            hash: hex::encode(v.hash),
            parents: v.header.parents.iter().map(hex::encode).collect(),
            author: hex::encode(v.author),
            author_name: names.get(&hex::encode(v.author)).cloned(),
            timestamp_ms: v.timestamp_ms,
            timestamp_utc: crate::record::documents::civil_utc(v.timestamp_ms),
            title: v.header.title.clone(),
            format: crate::record::documents::Format::from_wire(v.header.format).as_str(),
            body_hash: hex::encode(v.header.body_hash),
            body,
            is_head: doc.heads.contains(&v.hash),
            is_logical_head: doc.logical_heads.contains(&v.hash),
        });
    }
    versions.sort_by_key(|v| (v.timestamp_ms, v.hash.clone()));

    let fork_points_of_logical_heads = if doc.logical_heads.len() >= 2 {
        doc.fork_points_of_heads(&doc.logical_heads).iter().map(hex::encode).collect()
    } else {
        Vec::new()
    };
    let resolved = data.documents().resolved(&doc).await?;

    Ok(Json(DebugDump {
        node_name: state.config.node_name.clone(),
        doc_id: hex::encode(doc_id),
        heads: doc.heads.iter().map(hex::encode).collect(),
        logical_heads: doc.logical_heads.iter().map(hex::encode).collect(),
        display_head: doc.display_head().map(|v| hex::encode(v.hash)),
        fork_points_of_logical_heads,
        resolution: match resolved.resolution {
            crate::record::documents::Resolution::Single => "single",
            crate::record::documents::Resolution::Merged => "merged",
            crate::record::documents::Resolution::Conflict => "conflict",
        },
        resolved_body: resolved.body,
        versions,
    }))
}

// ---------------------------------------------------------------------------------------------
// The live cache stream (PROJECT_PLAN, The Browser Is a View - Stage 1 as built).
//
// A read-only WebSocket per identity, downstream only: the node streams the same view rows the
// HTTP reads serve - profile fields, doc summaries, the taxonomy roster - and the browser
// mirrors them into Dexie. The v1 simplifications, named:
//
// - **Whole-kind refresh, not row deltas**: an update carries every row of each kind (the
//   degenerate delta - same shapes, idempotent to apply). Row-level deltas are a refinement
//   for when a library is big enough to care.
// - **The cursor is a frontier fingerprint** (BLAKE3 over the identity's sorted chain heads -
//   resync's change detector, hashed). A reconnect whose cursor still matches goes straight to
//   live; ANY doubt - absent, stale, garbage - gets a full snapshot. "Drop the cache and
//   re-stream" is the design's own answer, so incremental catch-up beyond nothing-changed is
//   deliberately not built.
// - **Change detection is a 1s poll per socket** (recompute the fingerprint, compare). One
//   tiny query per second per open tab; a write lands on the browser within ~1-2s. A
//   node-internal broadcast bus is the refinement if per-socket polling ever shows up in a
//   profile.
//
// Client messages are ignored (the socket is read-only by doctrine - mutations are POSTs);
// reading them anyway is what lets tungstenite answer pings and notice close frames.

#[derive(Deserialize)]
struct StreamQuery {
    cursor: Option<String>,
}

/// One streamed payload. `snapshot` tells the browser to clear-and-replace every kind (its
/// cursor was absent or doubtful); `update` refreshes only the kinds whose chains moved (the
/// per-kind stamps below) - an absent kind means "unchanged", never "empty"; `live` is "your
/// cursor still holds, nothing to send".
#[derive(Serialize)]
struct StreamMessage {
    #[serde(rename = "type")]
    kind: &'static str,
    cursor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<Vec<imaol::ProfileField>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    docs: Option<Vec<DocSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    taxonomies: Option<Vec<TaxonomyRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search: Option<Vec<crate::record::documents::SearchRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contacts: Option<Vec<ContactRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    buckets: Option<Vec<BucketRow>>,
    /// Update-path deltas for the keyed kinds (contacts by root; docs and search by doc_id):
    /// the tables that grow with popularity or account lifetime ship changed-or-new rows and
    /// removed keys instead of themselves, and the client upserts/deletes WITHOUT clearing.
    /// A snapshot always carries the whole kind instead - as does the first movement of a
    /// kind after a "live" reconnect, because a fresh socket has no diff baseline and a
    /// whole-kind refresh is the one shape that carries removals without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    contacts_changed: Option<Vec<ContactRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    contacts_removed: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    docs_changed: Option<Vec<DocSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    docs_removed: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_changed: Option<Vec<crate::record::documents::SearchRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    search_removed: Option<Vec<String>>,
    /// The bell's unread count (2026-08-28, the dock badge) - sent on every snapshot and
    /// whenever it changes, alone on a `live` frame when nothing else did. Not a view of
    /// the user db like the kinds above: derived rows live in node.db, so the fold nudges
    /// the stream when it writes them, and the loop recounts on every wake.
    #[serde(skip_serializing_if = "Option::is_none")]
    unread: Option<u64>,
    /// The chat dock badge (Curtis, 2026-09-19): messages said in this persona's active
    /// rooms since they last looked, by others - sent as the bell's count is, absent when
    /// unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    unread_chat: Option<u64>,
    /// The corner cloud's face (plans/SYNC_STATUS.md, piece 3), when it changed - on every frame
    /// kind, like the badges.
    #[serde(skip_serializing_if = "Option::is_none")]
    sync: Option<crate::syncstatus::FaceNow>,
    /// What the attention watcher just said about this persona (plans/TOASTS.md): the words the
    /// desktop app or Web Push would show, for the open page to show as toasts. Alone on a `live`
    /// frame, as it happens; never on a snapshot - the first look announces nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    alerts: Option<Vec<StreamAlert>>,
}

/// One alert, as a page shows it: no picture - a toast is words.
#[derive(Serialize)]
struct StreamAlert {
    title: String,
    body: String,
    route: String,
}

impl StreamMessage {
    /// A payload carrying nothing but the verdict and the cursor.
    fn quiet(kind: &'static str, cursor: String) -> Self {
        StreamMessage {
            kind,
            cursor,
            profile: None,
            docs: None,
            taxonomies: None,
            search: None,
            contacts: None,
            buckets: None,
            contacts_changed: None,
            contacts_removed: None,
            docs_changed: None,
            docs_removed: None,
            search_changed: None,
            search_removed: None,
            unread: None,
            unread_chat: None,
            sync: None,
            alerts: None,
        }
    }
}

/// The stream's change detector, split BY KIND: one frontier read (resync's fingerprint -
/// sorted `(author, service, floor, head)` rows, plus the view epoch for changes frontiers
/// can't see, like a body arriving by backfill) feeds four group stamps, so an update
/// regathers only the kinds whose chains actually moved. A contact dial no longer re-runs
/// the search indexer; a note save no longer re-serializes the roster. The public cursor
/// token hashes all four, so its equality semantics are exactly the old single cursor's.
#[derive(Clone, PartialEq)]
struct StreamStamp {
    profile: [u8; 32],
    /// docs + search: the two wire kinds that move together (versions, annotations, bodies).
    documents: [u8; 32],
    /// taxonomies + buckets: the doc-meta organizers.
    organizers: [u8; 32],
    contacts: [u8; 32],
}

impl StreamStamp {
    fn token(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        for part in [&self.profile, &self.documents, &self.organizers, &self.contacts] {
            hasher.update(part);
        }
        // The app's own pictures move with the build, not with any chain.
        hasher.update(&crate::builtin::fingerprint());
        // So does the rows' shape: a field a new build adds (`DocSummary::words`) is in no row a
        // mirror already holds, and nothing on any chain moves to resend them.
        hasher.update(&STREAM_ROW_SHAPE.to_le_bytes());
        hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
        hasher.finalize().to_hex().to_string()
    }
}

/// Bump when a streamed row gains, loses or changes a field (Curtis, 2026-10-23: the bulk panel's
/// word count never showed on a node restarted onto it, the mirror's rows being from before it). It
/// is in every cursor, so the next connect after a bump is a snapshot - every row resent, in the
/// new shape - rather than a "live" that keeps the old rows. A release forces one too (the
/// version), in case a bump was forgotten; this is for builds between releases.
const STREAM_ROW_SHAPE: u32 = 1;

async fn stream_stamp(
    db: &crate::db::Db,
    view_epoch: u64,
    roster: [u8; 32],
) -> Result<StreamStamp, AppError> {
    use ringtome_proto::registry::service;
    let mut frontiers =
        crate::net::sync::local_frontiers(db, true).await.map_err(AppError::Internal)?;
    frontiers.sort_by_key(|f| (f.author, f.service));
    // Which groups one service's movement can influence - CONSERVATIVE by construction:
    // identity chains and unknown services touch everything (a key-epoch entry can unlock
    // private folds anywhere), because a wrong "nothing" is a stale mirror while a wrong
    // "everything" is one extra gather.
    let mut parts: [Vec<u8>; 4] = Default::default(); // profile, documents, organizers, contacts
    for f in &frontiers {
        let touched: &[usize] = match f.service {
            service::PROFILE_PUBLIC => &[0],
            service::POSTS | service::DOCUMENTS_PRIVATE => &[1],
            service::DOC_META_PRIVATE => &[1, 2],
            service::GENERAL_PRIVATE => &[3],
            // A published edge moves no group. It is an ECHO of a ledger write that already
            // fired its own contacts update, and nothing the stream ships is derived from it -
            // so counting it would emit a second update carrying an empty delta. (It shared
            // the contacts group until 2026-08-09, harmlessly, because the follows-public
            // chain had no writers; public-by-default gave it some and the spurious update
            // appeared immediately, as a live-cache test failure.)
            service::FOLLOWS_PUBLIC => &[],
            // Inbox notices likewise: the bell polls its own endpoint, and no streamed view
            // reads them. Named explicitly so they do not fall to the catch-all below and
            // spuriously invalidate documents and the profile on every delivery.
            service::INBOX_TRUSTED | service::INBOX_STRANGER => &[],
            // A moderation list is read through its own endpoint (moderation.rs); no streamed
            // view is derived from it.
            service::MODERATION_PUBLIC => &[],
            _ => &[0, 1, 2, 3],
        };
        for &i in touched {
            parts[i].extend_from_slice(&f.author);
            parts[i].extend_from_slice(&f.service.to_be_bytes());
            parts[i].extend_from_slice(&f.floor.to_be_bytes());
            parts[i].extend_from_slice(&f.head.to_be_bytes());
        }
    }
    parts[1].extend_from_slice(&view_epoch.to_be_bytes());
    // A contact's name, picture, banner or heartbeat changing moves no chain of this persona's:
    // the digest of their contacts' byline rows stands in for it (`roster_digest`).
    parts[3].extend_from_slice(&roster);
    let stamp = |i: usize| *blake3::hash(&parts[i]).as_bytes();
    Ok(StreamStamp {
        profile: stamp(0),
        documents: stamp(1),
        organizers: stamp(2),
        contacts: stamp(3),
    })
}

#[derive(Serialize)]
struct ContactRow {
    /// The other persona's root, hex - the row key, and what /id/<root> opens.
    root: String,
    /// The persona's SELF-CONFIGURED display name, joined from their own profile when this
    /// node happens to hold it (hosted, or foreign-fetched) - absent otherwise, honestly.
    /// One of the three names a person wears (self-name / your nickname / the speakable
    /// words); the nickname rides `facts` like every other private judgment.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Their avatar's public doc_id, same join, same honesty.
    #[serde(skip_serializing_if = "Option::is_none")]
    avatar: Option<String>,
    /// ...and their banner's (2026-09-28: the People app's rows wear it).
    #[serde(skip_serializing_if = "Option::is_none")]
    banner: Option<String>,
    /// Their last heartbeat's UTC date (heartbeat.rs, 2026-09-29): "active today", and the People
    /// page's "recent activity" order.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_active: Option<String>,
    /// The domain they claim, once this node has found that it names them back (domains.rs).
    #[serde(skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
    /// The ledger's facts for them, as written (trust, interest, interest_rebroadcasts,
    /// edges_public, blocked, nickname - and whatever future dials add).
    facts: std::collections::BTreeMap<String, String>,
}

// The self-claims join used to live here as `contact_self_claims`, opening each contact's
// database per gather - every stream snapshot re-opened every contact's encrypted file to
// re-learn a name that almost never changes. The byline cache (src/profiles.rs) is that join
// materialized at node level, refreshed on the frontier map's edge; the roster now reads one
// table for the whole list.

/// Which stamp groups moved - the gather below reads only these.
struct Moved {
    profile: bool,
    documents: bool,
    organizers: bool,
    contacts: bool,
}

impl Moved {
    fn all() -> Self {
        Moved { profile: true, documents: true, organizers: true, contacts: true }
    }

    fn since(prev: &StreamStamp, now: &StreamStamp) -> Self {
        Moved {
            profile: prev.profile != now.profile,
            documents: prev.documents != now.documents,
            organizers: prev.organizers != now.organizers,
            contacts: prev.contacts != now.contacts,
        }
    }
}

/// The reader's contacts' byline rows, digested (profiles.rs `digest`, 2026-09-29): the contacts
/// stamp's stand-in for a contact's name, picture, banner or heartbeat changing.
async fn roster_digest(state: &AppState, data: &store::Store) -> [u8; 32] {
    let roots: Vec<String> =
        data.contacts().await.unwrap_or_default().into_iter().map(|(root, _)| root).collect();
    crate::profiles::digest(&state.node_db, &roots).await
}

/// The roster as the stream ships it.
async fn contact_rows(state: &AppState, data: &store::Store) -> Result<Vec<ContactRow>, AppError> {
    let ledger = data.contacts().await?;
    let roots: Vec<String> = ledger.iter().map(|(root, _)| root.clone()).collect();
    let bylines = crate::profiles::bylines(&state.node_db, &roots).await.unwrap_or_default();
    Ok(ledger
        .into_iter()
        .map(|(root, facts)| {
            let byline = bylines.get(&root).cloned().unwrap_or_default();
            ContactRow {
                root,
                name: byline.name,
                avatar: byline.avatar,
                banner: byline.banner,
                last_active: byline.last_active,
                domain: byline.domain,
                facts,
            }
        })
        .collect())
}

/// This socket's diff baselines for the keyed kinds: per row, a FINGERPRINT of what was last
/// shipped, never the row itself - search token bags are the stream's biggest rows, and the
/// socket must not hold a second copy of the store. `None` means unprimed (a fresh socket, or
/// a snapshot forcing whole): the kind's next movement ships whole and primes the baseline,
/// which is also what makes removals sound across a "live" reconnect - a whole-kind refresh
/// is the one shape that carries removals without a baseline to diff against.
#[derive(Default)]
struct Baselines {
    contacts: Option<std::collections::BTreeMap<String, [u8; 32]>>,
    docs: Option<std::collections::BTreeMap<String, [u8; 32]>>,
    search: Option<std::collections::BTreeMap<String, [u8; 32]>>,
}

/// What one keyed kind ships this frame: itself, or its diff.
enum KindShip<T> {
    Whole(Vec<T>),
    Delta { changed: Vec<T>, removed: Vec<String> },
}

/// Diff one keyed kind against the socket's baseline fingerprints and advance them. An
/// unprimed baseline ships whole; a primed one ships changed-or-new rows (fingerprint moved)
/// plus removed keys. A stamp that moved without visible change (a seen mark riding the same
/// service as the roster) diffs to an empty delta, and the caller ships nothing - the diff
/// is the filter the fingerprint is too coarse to be.
fn ship_kind<T: Serialize>(
    baseline: &mut Option<std::collections::BTreeMap<String, [u8; 32]>>,
    rows: Vec<T>,
    key_of: impl Fn(&T) -> String,
) -> Result<KindShip<T>, AppError> {
    let keyed = keyed_rows(rows, key_of)?;
    let next: std::collections::BTreeMap<String, [u8; 32]> =
        keyed.iter().map(|(key, hash, _)| (key.clone(), *hash)).collect();
    let ship = match baseline.take() {
        None => KindShip::Whole(keyed.into_iter().map(|(_, _, row)| row).collect()),
        Some(prev) => {
            let removed: Vec<String> =
                prev.keys().filter(|key| !next.contains_key(*key)).cloned().collect();
            let changed: Vec<T> = keyed
                .into_iter()
                .filter(|(key, hash, _)| prev.get(key) != Some(hash))
                .map(|(_, _, row)| row)
                .collect();
            KindShip::Delta { changed, removed }
        }
    };
    *baseline = Some(next);
    Ok(ship)
}

/// Rows with their keys and fingerprints: what a baseline is diffed against.
type Keyed<T> = Vec<(String, [u8; 32], T)>;

fn keyed_rows<T: Serialize>(
    rows: Vec<T>,
    key_of: impl Fn(&T) -> String,
) -> Result<Keyed<T>, AppError> {
    rows.into_iter()
        .map(|row| {
            let bytes = serde_json::to_vec(&row).map_err(|e| {
                AppError::Internal(anyhow::anyhow!("fingerprinting a stream row: {e}"))
            })?;
            Ok((key_of(&row), *blake3::hash(&bytes).as_bytes(), row))
        })
        .collect()
}

/// [`ship_kind`]'s diff, over rows already keyed and fingerprinted - which every socket of a
/// persona can share ([`shared_documents`]); only the rows this socket ships are cloned.
fn ship_keyed<T: Clone>(
    baseline: &mut Option<std::collections::BTreeMap<String, [u8; 32]>>,
    keyed: &Keyed<T>,
) -> KindShip<T> {
    let next: std::collections::BTreeMap<String, [u8; 32]> =
        keyed.iter().map(|(key, hash, _)| (key.clone(), *hash)).collect();
    let ship = match baseline.take() {
        None => KindShip::Whole(keyed.iter().map(|(_, _, row)| row.clone()).collect()),
        Some(prev) => {
            let removed: Vec<String> =
                prev.keys().filter(|key| !next.contains_key(*key)).cloned().collect();
            let changed: Vec<T> = keyed
                .iter()
                .filter(|(key, hash, _)| prev.get(key) != Some(hash))
                .map(|(_, _, row)| row.clone())
                .collect();
            KindShip::Delta { changed, removed }
        }
    };
    *baseline = Some(next);
    ship
}

/// One persona's documents and search rows at one documents stamp, keyed and fingerprinted.
struct DocumentRows {
    docs: Keyed<DocSummary>,
    search: Keyed<crate::record::documents::SearchRow>,
}

type DocumentsCell = tokio::sync::OnceCell<std::sync::Arc<DocumentRows>>;
type DocumentsSlot = std::sync::Arc<DocumentsCell>;
/// Per persona: the stamp its slot was built for, and the slot.
type DocumentSlots = std::collections::HashMap<String, ([u8; 32], std::sync::Weak<DocumentsCell>)>;

/// Per persona, the latest stamp's slot - held weakly, so the rows live only while a socket is
/// shipping them.
static DOCUMENT_ROWS: std::sync::LazyLock<std::sync::Mutex<DocumentSlots>> =
    std::sync::LazyLock::new(Default::default);

/// The documents part of a gather, built ONCE per persona per documents stamp and shared by every
/// socket that wants it (2026-10-03: with five tabs open, one save cost each tab its own whole
/// rebuild of the document list and search rows - ~300 ms apiece, queued on the persona's one
/// connection, ~1.5 s of it per save). The first socket to ask builds; the rest await that build;
/// each then diffs against its own baseline. A failed build is not remembered.
/// The fastest a stream rebuilds on writes.
const STREAM_REBUILD_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

async fn shared_documents(
    data: &store::Store,
    root: &str,
    stamp: [u8; 32],
) -> Result<std::sync::Arc<DocumentRows>, AppError> {
    let slot: DocumentsSlot = {
        let mut slots = DOCUMENT_ROWS.lock().unwrap_or_else(|e| e.into_inner());
        match slots
            .get(root)
            .and_then(|(at, weak)| (*at == stamp).then(|| weak.upgrade()).flatten())
        {
            Some(live) => live,
            None => {
                let fresh: DocumentsSlot = Default::default();
                slots.insert(root.to_string(), (stamp, std::sync::Arc::downgrade(&fresh)));
                slots.retain(|_, (_, weak)| weak.strong_count() > 0);
                fresh
            }
        }
    };
    slot.get_or_try_init(|| async {
        let started = std::time::Instant::now();
        // The search index refreshed ONCE (2026-10-03): `implicit_tags` used to refresh it to
        // read its word counts, and the search rows refreshed it again - two passes over every
        // document per update. The rows refreshed here are the ones shipped.
        let search = data.documents().search_rows().await?;
        let search_ms = started.elapsed().as_millis() as u64;
        let (rows, _undecryptable) = data.documents().summaries().await?;
        let annots = annotation_map(data).await?;
        let buckets = bucket_map(data).await?;
        let pinned = data.documents().pinned().await?;
        let implicit = data.documents().implicit_tags_as_indexed().await?;
        let docs: Vec<DocSummary> =
            rows.into_iter().map(|r| summarize(r, &annots, &buckets, &pinned, &implicit)).collect();
        let docs = with_builtins(docs, &annots, &buckets, &pinned);
        let built = DocumentRows {
            docs: keyed_rows(docs, |d| d.doc_id.clone())?,
            search: keyed_rows(search, |s| s.doc_id.clone())?,
        };
        // The stream runs outside any request, so the request tally never sees it: say its
        // cost here when it is worth reading - once per stamp now, however many tabs share it.
        let total_ms = started.elapsed().as_millis() as u64;
        if total_ms >= 250 {
            tracing::info!(total_ms, search_ms, "stream documents gather");
        }
        Ok::<_, AppError>(std::sync::Arc::new(built))
    })
    .await
    .cloned()
}

/// Gather the moved kinds into one payload. `baselines` is this socket's memory of what it
/// last shipped (fingerprints, per row) for the kinds big enough to earn diffs - the roster
/// scales with popularity, docs and search with account lifetime, and re-shipping either
/// whole because one row moved was most of the stream's byte bill.
async fn gather(
    state: &AppState,
    data: &store::Store,
    kind: &'static str,
    cursor: String,
    moved: Moved,
    documents_stamp: [u8; 32],
    baselines: &mut Baselines,
) -> Result<StreamMessage, AppError> {
    let mut msg = StreamMessage::quiet(kind, cursor);
    if kind == "snapshot" {
        // A snapshot is clear-and-replace on the client, so every kind ships whole and the
        // baselines re-prime from what it carried.
        *baselines = Baselines::default();
    }
    if moved.profile {
        msg.profile = Some(data.profile().all().await?);
    }
    if moved.documents {
        let rows = shared_documents(data, &hex::encode(data.root()), documents_stamp).await?;
        match ship_keyed(&mut baselines.docs, &rows.docs) {
            KindShip::Whole(rows) => msg.docs = Some(rows),
            KindShip::Delta { changed, removed } => {
                msg.docs_changed = (!changed.is_empty()).then_some(changed);
                msg.docs_removed = (!removed.is_empty()).then_some(removed);
            }
        }
        match ship_keyed(&mut baselines.search, &rows.search) {
            KindShip::Whole(rows) => msg.search = Some(rows),
            KindShip::Delta { changed, removed } => {
                msg.search_changed = (!changed.is_empty()).then_some(changed);
                msg.search_removed = (!removed.is_empty()).then_some(removed);
            }
        }
    }
    if moved.organizers {
        msg.taxonomies = Some(
            data.taxonomies()
                .all()
                .await?
                .into_iter()
                .map(|t| TaxonomyRow {
                    taxonomy_id: hex::encode(t.taxonomy_id),
                    title: t.title,
                    members: t.members,
                })
                .collect(),
        );
        msg.buckets = Some(
            data.buckets()
                .roster()
                .await?
                .into_iter()
                .map(|b| BucketRow { name: b.name, app: b.app, members: b.members })
                .collect(),
        );
    }
    if moved.contacts {
        let rows = contact_rows(state, data).await?;
        match ship_kind(&mut baselines.contacts, rows, |c| c.root.clone())? {
            KindShip::Whole(rows) => msg.contacts = Some(rows),
            KindShip::Delta { changed, removed } => {
                msg.contacts_changed = (!changed.is_empty()).then_some(changed);
                msg.contacts_removed = (!removed.is_empty()).then_some(removed);
            }
        }
    }
    Ok(msg)
}

async fn stream_handler(
    session: Session,
    State(state): State<AppState>,
    Path(root): Path<String>,
    Query(query): Query<StreamQuery>,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Result<Response, AppError> {
    // Gate BEFORE upgrading: a stranger never gets a socket at all.
    super::require_owned(&state.node_db, &session.account.id, &root).await?;
    let account_id = session.account.id;
    Ok(ws.on_upgrade(move |socket| async move {
        if let Err(e) = serve_stream(socket, state, account_id, root.clone(), query.cursor).await {
            tracing::debug!(%root, "live-cache stream ended: {e:#}");
        }
    }))
}

async fn serve_stream(
    mut socket: axum::extract::ws::WebSocket,
    state: AppState,
    account_id: uuid::Uuid,
    root: String,
    client_cursor: Option<String>,
) -> anyhow::Result<()> {
    use axum::extract::ws::Message;

    // Opened once and held: keystore unseal per message would be silly.
    let data = store::open(&state, &account_id, &root)
        .await
        .map_err(|e| anyhow::anyhow!("opening store for stream: {e}"))?;
    let db = state
        .user_dbs
        .held(&root)
        .await
        .map_err(|e| anyhow::anyhow!("opening db for stream: {e}"))?;

    let mut stamp =
        stream_stamp(&db, state.view_epochs.get(&root), roster_digest(&state, &data).await)
            .await
            .map_err(anyhow::Error::new)?;
    // This socket's per-row fingerprints of what it last shipped, per keyed kind. Fresh
    // sockets start unprimed on purpose - a kind's first movement ships whole (see
    // `Baselines`), which is what keeps removals sound across a "live" reconnect without
    // the connect paying a priming read.
    let mut baselines = Baselines::default();

    // First word: live if the client's cursor still holds, a full snapshot on any doubt.
    let mut first = if client_cursor.as_deref() == Some(stamp.token().as_str()) {
        StreamMessage::quiet("live", stamp.token())
    } else {
        gather(
            &state,
            &data,
            "snapshot",
            stamp.token(),
            Moved::all(),
            stamp.documents,
            &mut baselines,
        )
        .await
        .map_err(anyhow::Error::new)?
    };
    // The badge's number rides the first frame whatever its kind: a reconnect whose
    // cursor still holds has no snapshot, but its badge may be stale.
    let mut last_unread = unread_count(&state, &data, &root).await.map_err(anyhow::Error::new)?;
    first.unread = Some(last_unread);
    let mut last_chat =
        unseen_chat_count(&state, &data, &root).await.map_err(anyhow::Error::new)?;
    first.unread_chat = Some(last_chat);
    // The corner cloud's face, on every first frame; then whenever it changes (the tick below).
    let mut bodies_waiting =
        crate::net::bodies::waiting(&state.node_db, &root).await.map(|w| w.coming).unwrap_or(0);
    let mut last_face = state.sync_ledger.face(&root, bodies_waiting);
    first.sync = Some(last_face);
    let mut ticks: u64 = 0;
    // This page listens for its persona's alerts while the socket is open (plans/TOASTS.md);
    // the claim lets go when this function returns, however it returns. Subscribed before the
    // first frame, so nothing said between the two is missed.
    let _watching = state.attention.watch_stream(&root);
    let mut alerts = state.attention.subscribe();
    socket.send(Message::Text(serde_json::to_string(&first)?.into())).await?;

    // A local write pings the write-nudge bus (Db::nudge_sync), so a save reflects in every
    // open browser in a round-trip instead of up to a full tick later. The tick stays as the
    // backstop - it catches anything the nudge misses (a write during a send, a body arriving
    // by backfill that bumped view_epochs) - so nudging is pure latency, never correctness.
    let mut nudge = Some(state.user_dbs.subscribe_writes());
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The tick's stat-guard (the sweeps' idiom): a quiet persona's tick is two syscalls, not
    // a stamp over the whole entries table - per second, per open socket, that was most of
    // the stream's idle cost. Recorded BEFORE stamping, so a write landing mid-stamp moves
    // mtime past the guard and the next tick re-runs one round instead of skipping a change.
    let mut guard: Option<(Option<i64>, u64, u64)> = None;
    // When this stream last rebuilt on a write (`STREAM_REBUILD_EVERY`).
    let mut rebuilt_at: Option<std::time::Instant> = None;
    loop {
        tokio::select! {
            _ = tick.tick() => {
                // The cloud moves on its own clock, not the database's: looked at every tick,
                // sent only when its face changes. The bodies count is two small reads, taken
                // every fifth.
                ticks += 1;
                if ticks.is_multiple_of(5) {
                    bodies_waiting = crate::net::bodies::waiting(&state.node_db, &root)
                        .await
                        .map(|w| w.coming)
                        .unwrap_or(0);
                }
                let face = state.sync_ledger.face(&root, bodies_waiting);
                if face.face != last_face.face || (face.face != crate::syncstatus::Face::Idle && face != last_face) {
                    last_face = face;
                    let mut quiet = StreamMessage::quiet("live", stamp.token());
                    quiet.sync = Some(face);
                    socket.send(Message::Text(serde_json::to_string(&quiet)?.into())).await?;
                }
                let now_guard = (state.user_dbs.db_mtime_ms(&root), state.view_epochs.get(&root), crate::profiles::epoch());
                if guard == Some(now_guard) { continue; }
                guard = Some(now_guard);
            }
            // Only OUR identity's writes. The nudge names who wrote, so a node carrying many
            // personas no longer wakes every open stream whenever anyone anywhere saves; a
            // lagged nudge (None) still wakes us, because a receiver that missed pings cannot
            // rule itself out. A nudge always re-stamps (guard cleared): it is the write's
            // own announcement, and the guard exists only to spare quiet ticks.
            who = crate::db::await_write_nudge(&mut nudge) => {
                if who.is_some_and(|w| w != root) { continue; }
                guard = None;
                // At most one rebuild a beat, whatever lands in it (plans/CACHE.md, Stage 4): an
                // upload writes several entries a song, and each rebuilt every open tab's document
                // list and recounted its badges - the whole doc-meta view, ~950 ms, ten times a
                // minute on the live server. A write after a quiet spell goes at once; a burst
                // waits out the beat and is answered once, with everything that landed in it.
                if let Some(at) = rebuilt_at {
                    if let Some(rest) = STREAM_REBUILD_EVERY.checked_sub(at.elapsed()) {
                        tokio::time::sleep(rest).await;
                        if let Some(rx) = nudge.as_mut() {
                            while rx.try_recv().is_ok() {}
                        }
                    }
                }
                rebuilt_at = Some(std::time::Instant::now());
            }
            said = alerts.recv() => {
                match said {
                    Ok(alert) if alert.root == root => {
                        let mut quiet = StreamMessage::quiet("live", stamp.token());
                        quiet.alerts = Some(vec![StreamAlert {
                            title: alert.title,
                            body: alert.body,
                            route: alert.route,
                        }]);
                        socket.send(Message::Text(serde_json::to_string(&quiet)?.into())).await?;
                        continue;
                    }
                    // Someone else's, or a burst this socket fell behind on: the oldest news
                    // is the least worth showing (`Attention::subscribe`).
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    // The announcer is gone: the node is shutting down.
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    None | Some(Err(_)) => return Ok(()), // gone
                    Some(Ok(Message::Close(_))) => return Ok(()),
                    // Read-only socket: client payloads are ignored, not honored - mutations
                    // are HTTP POSTs. (Ping/pong is handled inside the websocket layer.)
                    Some(Ok(_)) => continue, // a client message never triggers a gather
                }
            }
        }
        // Reached after a guarded tick or a nudge: re-stamp, and push only what moved.
        let now =
            stream_stamp(&db, state.view_epochs.get(&root), roster_digest(&state, &data).await)
                .await
                .map_err(anyhow::Error::new)?;
        // The badge recounts on every wake - the derived fold's nudge is a wake with no
        // stamp change behind it, and the watermark write is a wake with one.
        let unread = unread_count(&state, &data, &root).await.map_err(anyhow::Error::new)?;
        let unread_changed = unread != last_unread;
        last_unread = unread;
        let chat = unseen_chat_count(&state, &data, &root).await.map_err(anyhow::Error::new)?;
        let chat_changed = chat != last_chat;
        last_chat = chat;
        if now != stamp {
            let moved = Moved::since(&stamp, &now);
            stamp = now;
            let mut update = gather(
                &state,
                &data,
                "update",
                stamp.token(),
                moved,
                stamp.documents,
                &mut baselines,
            )
            .await
            .map_err(anyhow::Error::new)?;
            if unread_changed {
                update.unread = Some(unread);
            }
            if chat_changed {
                update.unread_chat = Some(chat);
            }
            socket.send(Message::Text(serde_json::to_string(&update)?.into())).await?;
        } else if unread_changed || chat_changed {
            let mut quiet = StreamMessage::quiet("live", stamp.token());
            if unread_changed {
                quiet.unread = Some(unread);
            }
            if chat_changed {
                quiet.unread_chat = Some(chat);
            }
            socket.send(Message::Text(serde_json::to_string(&quiet)?.into())).await?;
        }
    }
}

#[cfg(test)]
mod media_info_tests {
    use super::MediaInfo;
    use crate::record::documents::Version;
    use ringtome_proto::registry::doc_format;
    use ringtome_proto::DocHeaderPlain;

    /// A minimal header carrying just the fields `MediaInfo::of` reads; everything else is inert.
    fn header(
        format: Option<u64>,
        width: Option<u32>,
        height: Option<u32>,
        duration_ms: Option<u64>,
        thumb_hash: Option<[u8; 32]>,
        preview_hash: Option<[u8; 32]>,
    ) -> Version {
        Version {
            hash: [0u8; 32],
            timestamp_ms: 0,
            author: [0u8; 32],
            header: DocHeaderPlain {
                im: false,
                dated_ms: None,
                animation: false,
                part_of: None,
                trusted_only: false,
                settled: false,
                doc_id: [0u8; 16],
                parents: vec![],
                file_hash: [0u8; 32],
                body_hash: [0u8; 32],
                title: String::new(),
                format,
                width,
                height,
                duration_ms,
                thumb_hash,
                preview_hash,
                refs: Vec::new(),
                genesis_ms: None,
                reply_to: None,
                thread_root: None,
                sealed_title: None,
                seal_of: None,
                onward: false,
                prints: Default::default(),
            },
        }
    }

    /// A text document has no media facts at all - the serialized `media` is `null`, and the
    /// handler reads that absence as "inline the body as text".
    #[test]
    fn text_has_no_media() {
        assert!(MediaInfo::of(&header(None, None, None, None, None, None)).is_none());
        let marquee = header(Some(doc_format::MARQUEE), None, None, None, None, None);
        assert!(MediaInfo::of(&marquee).is_none());
    }

    /// A still image (the AVIF lane): dimensions and a thumbnail, no duration, no preview.
    #[test]
    fn still_image_facts() {
        let v = header(Some(doc_format::AVIF), Some(800), Some(600), None, Some([1u8; 32]), None);
        let m = MediaInfo::of(&v).expect("image is media");
        assert_eq!((m.width, m.height), (Some(800), Some(600)));
        assert_eq!(m.duration_ms, None);
        assert!(m.has_thumb, "the image lane always makes a thumbnail");
        assert!(!m.has_preview, "a still has no hover-preview clip");
    }

    /// Audio (the Opus lane): a duration and a waveform thumbnail, but no dimensions and no preview.
    #[test]
    fn audio_facts() {
        let v = header(Some(doc_format::OGG_OPUS), None, None, Some(90_000), Some([2u8; 32]), None);
        let m = MediaInfo::of(&v).expect("audio is media");
        assert_eq!((m.width, m.height), (None, None), "audio has no dimensions");
        assert_eq!(m.duration_ms, Some(90_000));
        assert!(m.has_thumb, "the decode lane draws a waveform");
        assert!(!m.has_preview);
    }

    /// WebM video (the AV1 lane): the only kind that carries a hover-preview - poster AND preview.
    #[test]
    fn video_has_preview() {
        let v = header(
            Some(doc_format::WEBM_AV1),
            Some(320),
            Some(180),
            Some(12_000),
            Some([3u8; 32]),
            Some([4u8; 32]),
        );
        let m = MediaInfo::of(&v).expect("video is media");
        assert_eq!(m.duration_ms, Some(12_000));
        assert!(m.has_thumb, "video fills the thumbnail slot with a poster");
        assert!(m.has_preview, "WebM-output video carries a hover-preview clip");
    }

    /// A self-animating APNG (transparent silent animation): a poster, but never a preview clip.
    #[test]
    fn apng_has_poster_no_preview() {
        let v = header(
            Some(doc_format::APNG),
            Some(256),
            Some(256),
            Some(3_000),
            Some([5u8; 32]),
            None,
        );
        let m = MediaInfo::of(&v).expect("apng is media");
        assert!(m.has_thumb, "the APNG lane still produces a poster");
        assert!(!m.has_preview, "APNG animates itself; no separate preview clip");
    }
}

#[cfg(test)]
mod notification_dedup_tests {
    use super::*;

    fn derived(author: &str, kind: &str) -> NotificationItem {
        NotificationItem {
            author: author.to_string(),
            kind: kind.to_string(),
            doc_id: String::new(),
            doc_title: None,
            doc_published_ms: None,
            claimed_name: None,
            trust: None,
            interest: None,
            detail: None,
            group: None,
            group_name: None,
            updated_ms: 1,
            seen: false,
            stranger: false,
            author_name: None,
            author_avatar: None,
        }
    }

    fn arrived(sender: &str, kind: &str) -> crate::inbox::Notice {
        crate::inbox::Notice {
            sender_root: sender.to_string(),
            kind: kind.to_string(),
            trust: None,
            interest: None,
            doc_id: None,
            detail: None,
            timestamp_ms: 1,
            display_name: None,
            service: ringtome_proto::registry::service::INBOX_STRANGER,
        }
    }

    #[test]
    fn a_fact_the_fold_already_derived_is_not_shown_twice() {
        let derived_rows = vec![derived("aaa", "public-edge")];
        let kept = undelivered_twice(&derived_rows, vec![arrived("aaa", "public-edge")]);
        assert!(kept.is_empty(), "the same fact from both paths renders once");
    }

    #[test]
    fn dedup_is_per_fact_not_per_person() {
        let derived_rows = vec![derived("aaa", "public-edge")];
        let kept = undelivered_twice(
            &derived_rows,
            vec![arrived("aaa", "some-other-kind"), arrived("bbb", "public-edge")],
        );
        assert_eq!(
            kept.len(),
            2,
            "a different kind from the same sender, and the same kind from a different sender, \
             are both facts the fold did not derive"
        );
    }

    /// The dedup above matches on a string that two modules declare independently - the fold's
    /// own constant and the wire kind's name. They agree today, and if they ever stop the
    /// symptom is not a crash but the exact bug this fixes, quietly back. So: pin them equal.
    #[test]
    fn both_paths_spell_the_same_fact_the_same_way() {
        use ringtome_proto::deliver::notice_kind;
        for (derived, delivered) in [
            (crate::notifications::KIND_PUBLIC_EDGE, notice_kind::PUBLIC_EDGE),
            (crate::notifications::KIND_REBROADCAST, notice_kind::REBROADCAST),
            (crate::notifications::KIND_TAGGED, notice_kind::TAGGED),
            (crate::notifications::KIND_MENTIONED, notice_kind::MENTIONED),
            (crate::notifications::KIND_ROOM_MENTION, notice_kind::ROOM_MENTION),
            (crate::notifications::KIND_GROUP_INVITE, notice_kind::GROUP_INVITE),
        ] {
            assert_eq!(
                derived,
                notice_kind::name(delivered),
                "the derived fold and the delivered envelope must name this fact identically, \
                 or the notification dedup silently stops matching"
            );
        }
    }
}

#[cfg(test)]
mod persona_stamp_tests {
    use super::{bell_news_key, persona_stamp};

    /// The reported case (2026-10-09): a phone joins, and a share the desktop heard of - and the
    /// persona read past - in the spring arrives on the phone today. It is old news everywhere.
    #[test]
    fn a_joining_computers_backlog_is_old_news_and_writes_nothing() {
        let (said, read_past, phone_joined, arrived_on_phone) = (1_000, 5_000, 80_000, 90_000);
        let (stamp, say) =
            persona_stamp(arrived_on_phone, Some(said), None, read_past, phone_joined);
        assert_eq!(stamp, said, "stamped when it was said, not when the phone heard it");
        assert!(stamp <= read_past, "and so read, as it is on every other computer");
        assert!(!say, "a backlog the persona has seen is no write per row");
    }

    /// Something said after the last read, which this computer hears first: news, at its arrival,
    /// and the persona's other computers are told when that was.
    #[test]
    fn the_first_computer_to_hear_news_says_when() {
        let (stamp, say) = persona_stamp(9_000, Some(8_000), None, 5_000, 0);
        assert_eq!((stamp, say), (9_000, true));
    }

    /// The desktop heard it at 6_000 and wrote so; the phone hears it at 90_000. One persona,
    /// one moment: the earlier, and nobody writes again.
    #[test]
    fn a_later_computer_takes_the_persona_s_moment() {
        let (stamp, say) = persona_stamp(90_000, Some(5_500), Some(6_000), 5_000, 80_000);
        assert_eq!((stamp, say), (6_000, false));
        // ...and once the persona has read past it, it is read here too.
        assert!(persona_stamp(90_000, Some(5_500), Some(6_000), 7_000, 80_000).0 <= 7_000);
    }

    /// Arrival ordering's own case, kept (PROJECT_PLAN's One cursor): a share said while its
    /// author was offline, under the watermark, reaching a computer that was here all along. Its
    /// claim proves nothing about what the persona was shown - it is news, and said.
    #[test]
    fn a_late_arrival_with_an_old_claim_is_still_news_where_it_lands() {
        let (desktop_joined, said, read_past, arrived) = (100, 4_000, 5_000, 9_000);
        let (stamp, say) = persona_stamp(arrived, Some(said), None, read_past, desktop_joined);
        assert_eq!((stamp, say), (arrived, true), "unread, and the other computers are told");
        // The phone, joining later still, takes the desktop's word for it.
        let (on_phone, _) = persona_stamp(95_000, Some(said), Some(arrived), read_past, 90_000);
        assert_eq!(on_phone, arrived);
    }

    /// A row already read on this computer, with nobody's word for it - a row folded before the
    /// register existed - is left read, and costs no write.
    #[test]
    fn a_row_already_read_here_writes_nothing() {
        assert_eq!(persona_stamp(4_000, Some(3_900), None, 5_000, 0), (4_000, false));
    }

    /// A row folded before node rung 75 has no claim: the arrival stamp, as before, and no
    /// register traffic for it.
    #[test]
    fn an_unclaimed_row_reads_as_it_always_did() {
        assert_eq!(persona_stamp(9_000, None, None, 5_000, 0), (9_000, false));
    }

    /// The key names the news, not the row: a re-share is a new claim and so new news; the same
    /// claim folded twice is one.
    #[test]
    fn the_news_key_changes_with_the_claim_and_only_with_it() {
        let a = bell_news_key("rebroadcast", "bb", "11", 1_000);
        assert_eq!(a, bell_news_key("rebroadcast", "bb", "11", 1_000));
        assert_ne!(a, bell_news_key("rebroadcast", "bb", "11", 2_000));
        assert_ne!(a, bell_news_key("tagged", "bb", "11", 1_000));
    }
}
