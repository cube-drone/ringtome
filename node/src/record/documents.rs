//! Versioned documents (PROJECT_PLAN, Versioned Documents) - the notes app's storage.
//!
//! A document is a stable `doc_id` whose versions form a DAG. Each save appends one encrypted
//! `doc-header` entry to the `notes` chain (the version's identity is the entry's own hash;
//! `parents` are the entry hashes it was edited from) and writes the body as an encrypted file
//! in the file layer. The materializer folds headers into per-document DAGs and *detects*
//! divergence - two versions sharing a parent - rather than resolving it: keep-both is the
//! universal never-lose answer, and merge is a later, per-format capability (NOTES_APP, The sync
//! model). Deliberately NOT a naive LWW fold: LWW-by-doc-id is the stale-tab failure that
//! silently destroys an afternoon of writing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::db::Db;
use anyhow::anyhow;
use anyhow::Context;
use ringtome_proto::registry::{content_print, doc_format, entry_type, service};
use ringtome_proto::{
    ContentPrints, DocHeaderPlain, Payload, PrivateRecord, SignedEntry, SigningKey,
};

use crate::error::AppError;
use crate::files::FileStore;
use crate::record::private::{encrypt_doc_header, open_doc_header, EpochKeys, Opened};

/// A document's body format. Plaintext is the default (absent on the wire); the enum grows
/// additively. Governs how the body is rendered and, for the text formats, merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Plaintext,
    Marquee,
    /// An AVIF image - the canonical stored image format. Every bitmap upload is transcoded to
    /// AVIF once at ingest; what's stored and served is always AVIF. Opaque bytes: no line-merge,
    /// no inline conflict, served natively. (Text is the only substrate with multiple mergeable
    /// grammars; a media type is self-describing - it IS its format.)
    Avif,
    /// Animated PNG: the canonical form for transparent, silent animated images (alpha survives,
    /// rendered in an `<img>`). Opaque bytes; keep-both on divergence.
    Apng,
    /// AV1-in-WebM (+ Opus): the canonical form for video and for opaque animation. `<video>`.
    WebmAv1,
    /// Ogg Opus: the canonical audio form. `<audio>`.
    OggOpus,
    /// A chat room (CHAT.md, ruling 1): a post whose title names the room and whose body
    /// (Marquee) describes it. Public only, minted from a Marquee draft by a publish that
    /// says so; text for every door that serves words.
    Room,
    /// A notebook published whole (PROJECT_PLAN's Books): the published tree as JSON. Public only.
    Book,
    /// A drawing (DRAWING.md): strokes as JSON, merged stroke-wise at read time (drawing.rs) - not
    /// text, never line-merged, never searched by its body; not media, inlined in the doc JSON like
    /// text. Private only.
    Drawing,
    /// A published mixtape (plans/MIXTAPES.md): the tracklist as JSON, the tracks its refs.
    /// Public only, minted from a Marquee draft by a publish that says so.
    Mixtape,
}

impl Format {
    /// From the header's raw `format` field. Absent = plaintext; an unknown id degrades to
    /// plaintext (safe: the source is shown, never mis-rendered as a format we don't have).
    pub fn from_wire(w: Option<u64>) -> Self {
        match w {
            Some(doc_format::MARQUEE) => Format::Marquee,
            Some(doc_format::AVIF) => Format::Avif,
            Some(doc_format::APNG) => Format::Apng,
            Some(doc_format::WEBM_AV1) => Format::WebmAv1,
            Some(doc_format::OGG_OPUS) => Format::OggOpus,
            Some(doc_format::BOOK) => Format::Book,
            Some(doc_format::ROOM) => Format::Room,
            Some(doc_format::DRAWING) => Format::Drawing,
            Some(doc_format::MIXTAPE) => Format::Mixtape,
            _ => Format::Plaintext,
        }
    }

    pub fn to_wire(self) -> Option<u64> {
        match self {
            Format::Plaintext => None,
            Format::Marquee => Some(doc_format::MARQUEE),
            Format::Avif => Some(doc_format::AVIF),
            Format::Apng => Some(doc_format::APNG),
            Format::WebmAv1 => Some(doc_format::WEBM_AV1),
            Format::OggOpus => Some(doc_format::OGG_OPUS),
            Format::Book => Some(doc_format::BOOK),
            Format::Room => Some(doc_format::ROOM),
            Format::Drawing => Some(doc_format::DRAWING),
            Format::Mixtape => Some(doc_format::MIXTAPE),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Format::Plaintext => "plaintext",
            Format::Marquee => "marquee",
            Format::Avif => "avif",
            Format::Apng => "apng",
            Format::WebmAv1 => "webm",
            Format::OggOpus => "opus",
            Format::Book => "book",
            Format::Room => "room",
            Format::Drawing => "drawing",
            Format::Mixtape => "mixtape",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "plaintext" => Some(Format::Plaintext),
            "marquee" => Some(Format::Marquee),
            "avif" => Some(Format::Avif),
            "apng" => Some(Format::Apng),
            "webm" => Some(Format::WebmAv1),
            "opus" => Some(Format::OggOpus),
            "book" => Some(Format::Book),
            "room" => Some(Format::Room),
            "drawing" => Some(Format::Drawing),
            "mixtape" => Some(Format::Mixtape),
            _ => None,
        }
    }

    /// Text formats merge line-wise and present conflicts inline; media formats are opaque
    /// (keep-both on divergence, served as bytes). This is the behavioral fork.
    pub fn is_mergeable_text(self) -> bool {
        matches!(self, Format::Plaintext | Format::Marquee | Format::Room)
    }

    /// The Content-Type for serving this body as bytes.
    pub fn mime(self) -> &'static str {
        match self {
            Format::Plaintext => "text/plain; charset=utf-8",
            Format::Marquee => "text/plain; charset=utf-8",
            Format::Avif => "image/avif",
            Format::Apng => "image/apng",
            Format::WebmAv1 => "video/webm",
            Format::OggOpus => "audio/ogg",
            Format::Book => "application/json",
            Format::Room => "text/plain; charset=utf-8",
            Format::Drawing => "application/json",
            Format::Mixtape => "application/json",
        }
    }
}

/// One decrypted version of a document, as materialized.
#[derive(Debug, Clone)]
pub struct Version {
    /// The version's identity: its entry hash.
    pub hash: [u8; 32],
    pub header: DocHeaderPlain,
    /// The entry's claimed timestamp - display ordering only, never load-bearing (No Clocks).
    pub timestamp_ms: i64,
    /// The leaf key that signed this version - which device wrote it. Free attribution for
    /// conflict labels (chains are per-key, keys are per-device).
    pub author: [u8; 32],
}

/// How long after first publication a post is FRESH: the span in which the network keeps every
/// copy of it current. A public post is editable forever (Curtis, 2026-10-02 - "sometimes I do,
/// in fact, want to go back and edit a post I made years and years ago"; it replaced the day's
/// freeze of 2026-08-15). What the day still bounds is the expensive part: a node holding only a
/// rebroadcast copy re-asks the author for a fresh post on the sweep's beat, and stops once it
/// is a day old - past that a copy may go stale, and is refreshed when someone opens the post
/// (`fragments::refresh_on_visit`). A follower holding the author's chain pays nothing either
/// way: an edit is one more entry on a chain it syncs anyway.
const FRESH_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// The window in force. LOCAL_TEST may shrink it at boot (`RINGTOME_TEST_FRESH_WINDOW_MS`) or
/// at runtime (`/test/fresh-window`, the `/test/revalidation` idiom) - a suite cannot wait a
/// day to watch a post go stale. 0 in the atomic means "no runtime override".
pub fn fresh_window_ms() -> i64 {
    let runtime = FRESH_WINDOW_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if runtime > 0 {
        return runtime;
    }
    if std::env::var("RINGTOME_LOCAL_TEST").is_ok() {
        if let Some(ms) =
            std::env::var("RINGTOME_TEST_FRESH_WINDOW_MS").ok().and_then(|v| v.parse::<i64>().ok())
        {
            return ms;
        }
    }
    FRESH_WINDOW_MS
}

/// See [`fresh_window_ms`]. Written only by the LOCAL_TEST endpoint.
pub static FRESH_WINDOW_OVERRIDE: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

/// One document: every decryptable version, threaded into a DAG.
#[derive(Debug, Default, Clone)]
pub struct Doc {
    /// Which world this document lives in: 'private' (encrypted, member-only) or 'public'
    /// (the POSTS lane, plaintext). One lane per document, whole; crossing is a copy.
    pub lane: String,
    pub versions: BTreeMap<[u8; 32], Version>,
    /// The DAG's true heads: versions no other version names as a parent. These are the
    /// `parents` a client's next save must list - folded heads included - so the fork heals
    /// through an ordinary write (commit-on-next-save).
    pub heads: Vec<[u8; 32]>,
    /// The heads after read-time folding: identical twins collapsed, ancestor echoes folded.
    /// What the user sees. Divergence is judged here - a fork whose sides carry the same words
    /// is not a decision anyone should be asked to make.
    pub logical_heads: Vec<[u8; 32]>,
}

impl Doc {
    /// Divergence as the USER experiences it: more than one logical head. The DAG may hold
    /// more heads than this; the extras carry no distinct words.
    pub fn diverged(&self) -> bool {
        self.logical_heads.len() > 1
    }

    /// The head to show by default: latest claimed timestamp, entry hash as the deterministic
    /// tiebreak - cosmetic choice only, every logical head stays a tap away.
    pub fn display_head(&self) -> Option<&Version> {
        self.logical_heads
            .iter()
            .filter_map(|h| self.versions.get(h))
            .max_by_key(|v| (v.timestamp_ms, v.hash))
    }

    /// Thread the loaded versions into the DAG: heads are versions no other version of the same
    /// doc names as a parent (a parent hash we don't hold - retention, or not yet synced - still
    /// counts as claimed: the child is a head either way), then the read-time folding decides
    /// which heads carry distinct words.
    fn thread(&mut self) {
        let claimed: HashSet<[u8; 32]> =
            self.versions.values().flat_map(|v| v.header.parents.iter().copied()).collect();
        self.heads = self.versions.keys().filter(|h| !claimed.contains(*h)).copied().collect();
        self.compute_logical_heads();
    }

    /// A version's substance: what the twin collapse and the echo fold compare. Body fingerprint AND title - a
    /// rename is real content, so a head that only renamed never folds.
    fn content_of(&self, hash: &[u8; 32]) -> Option<([u8; 32], &str)> {
        self.versions.get(hash).map(|v| (v.header.body_hash, v.header.title.as_str()))
    }

    /// All proper ancestors of a version we hold headers for (walks stop at retention gaps).
    fn ancestors(&self, of: &[u8; 32]) -> HashSet<[u8; 32]> {
        let mut out = HashSet::new();
        let mut stack: Vec<[u8; 32]> =
            self.versions.get(of).map(|v| v.header.parents.clone()).unwrap_or_default();
        while let Some(h) = stack.pop() {
            if out.insert(h) {
                if let Some(v) = self.versions.get(&h) {
                    stack.extend(v.header.parents.iter().copied());
                }
            }
        }
        out
    }

    /// The fork point(s) of two versions: their *maximal* common ancestors - common ancestors
    /// no other common ancestor descends from. Usually exactly one; criss-cross histories can
    /// produce several, and the echo fold then requires ALL of them to match (conservative:
    /// when in doubt, stay diverged - keep-both never loses words).
    pub(crate) fn fork_points(&self, a: &[u8; 32], b: &[u8; 32]) -> Vec<[u8; 32]> {
        self.fork_points_of_heads(&[*a, *b])
    }

    /// The same question for a whole head SET: the maximal common ancestors of every listed
    /// head at once. This is what the N-way merge pivots on - three devices editing the same
    /// paragraph simultaneously fork three ways from ONE version, and that version is the
    /// base all three diffs align against.
    pub(crate) fn fork_points_of_heads(&self, heads: &[[u8; 32]]) -> Vec<[u8; 32]> {
        let Some((first, rest)) = heads.split_first() else {
            return Vec::new();
        };
        let mut common_set = self.ancestors(first);
        for h in rest {
            let anc = self.ancestors(h);
            common_set.retain(|c| anc.contains(c));
        }
        let common: Vec<[u8; 32]> = common_set.into_iter().collect();
        let mut maximal: Vec<[u8; 32]> = common
            .iter()
            .copied()
            .filter(|c| !common.iter().any(|d| d != c && self.ancestors(d).contains(c)))
            .collect();
        // DETERMINISTIC order (claimed stamp, hash tiebreak - the house total order). The
        // intersection above iterates a HashSet, and the recursive virtual base is
        // order-sensitive: unsorted, two devices could synthesize DIFFERENT tangles from
        // identical DAGs - caught as a test flake by the test-unit tee, diagnosed as a
        // convergence bug.
        maximal.sort_by_key(|h| {
            self.versions.get(h).map(|v| (v.timestamp_ms, v.hash)).unwrap_or((i64::MIN, *h))
        });
        maximal
    }

    /// The read-time folding (NOTES_APP, The sync model): fold away DAG heads that carry no
    /// distinct words. Deterministic over chain data alone, so every device derives the same
    /// answer; nothing is written - the DAG heals when the next ordinary save lists all DAG
    /// heads as parents.
    fn compute_logical_heads(&mut self) {
        // The twin collapse: heads with the same substance collapse to one
        // representative (latest stamp, hash tiebreak - same cosmetic order as display).
        let mut groups: BTreeMap<([u8; 32], String), [u8; 32]> = BTreeMap::new();
        for h in &self.heads {
            let Some(v) = self.versions.get(h) else {
                continue;
            };
            let key = (v.header.body_hash, v.header.title.clone());
            match groups.get(&key) {
                Some(cur) => {
                    let cur_v = &self.versions[cur];
                    if (v.timestamp_ms, v.hash) > (cur_v.timestamp_ms, cur_v.hash) {
                        groups.insert(key, *h);
                    }
                }
                None => {
                    groups.insert(key, *h);
                }
            }
        }
        let mut logical: Vec<[u8; 32]> = groups.into_values().collect();
        logical.sort();

        // The echo fold: a head whose substance equals the fork point it shares
        // with a surviving sibling contributed nothing relative to that fork - exactly diff3's
        // degenerate case - and folds away. Content matching a DEEPER ancestor than the fork
        // point does not fold: relative to the fork, that side changed something too.
        loop {
            let mut folded = None;
            'search: for (i, h) in logical.iter().enumerate() {
                if logical.len() < 2 {
                    break;
                }
                for other in logical.iter().filter(|o| *o != h) {
                    let forks = self.fork_points(h, other);
                    if !forks.is_empty()
                        && forks.iter().all(|f| self.content_of(f) == self.content_of(h))
                    {
                        folded = Some(i);
                        break 'search;
                    }
                }
            }
            match folded {
                Some(i) => {
                    logical.remove(i);
                }
                None => break,
            }
        }
        self.logical_heads = logical;
    }
}

/// The materialized notes view: every document this identity's chains hold, keyed by doc_id.
#[derive(Debug, Default)]
pub struct DocumentsView {
    pub docs: BTreeMap<[u8; 16], Doc>,
    /// Headers we hold but cannot decrypt (wrong era for this device) - surfaced, not hidden.
    /// The HTTP list path now reports this via `list_heads` (same count, same reason); the
    /// field stays for full-view readers, so the number is never derivable-but-dropped.
    #[allow(dead_code)]
    pub undecryptable: usize,
}

/// One save, as the client asserts it: which document, edited from which version(s), the new
/// title and body. `parents` is empty at a document's genesis, the current head for an ordinary
/// save - the CLIENT asserts what it edited from; the materializer only ever detects the
/// consequences.
pub struct Save {
    pub doc_id: [u8; 16],
    pub parents: Vec<[u8; 32]>,
    pub title: String,
    pub body: Vec<u8>,
    /// A document's format is set at creation and carried, unchanged, on every save (a silent
    /// plaintext→marquee reinterpretation would sprout bullets from a `*`; conversion is a
    /// future explicit act). The client asserts it, like `parents`.
    pub format: Format,
    /// Media metadata for a media save (`None` for text). The ingest worker fills this in after
    /// transcoding: measured dimensions, optional duration, and the hash of the thumbnail blob it
    /// already stored. `body` for a media save is the transcoded AVIF, not the original upload.
    pub media: Option<MediaMeta>,
    /// The documents this body embeds - derived, never client-asserted: `Store::save` computes
    /// it from the body with the same parser the bake uses (own private docs only, external
    /// links excluded - a URL is not a document), so callers pass `Vec::new()` and the store
    /// overwrites. In the header it makes "which media does this note hold?" a field read
    /// instead of a decrypt-and-parse of every body - the unreferenced-media question, cheap.
    pub refs: Vec<[u8; 16]>,
}

/// What the ingest crush measured/produced, minus the bytes themselves - every field optional
/// because the media kinds differ: images/video carry dimensions but audio does not; video and
/// audio carry a duration but stills do not; images always have a thumbnail, audio has one only
/// when it decoded (a waveform), and video has none yet. Copied verbatim into the encrypted
/// header (which stores each as `Option`).
#[derive(Debug, Clone, Default)]
pub struct MediaMeta {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub thumb_hash: Option<[u8; 32]>,
    /// The file-layer hash of a silent AV1-in-WebM hover-preview clip, stored as its OWN sibling
    /// blob (like `thumb_hash`). Video WebM output only; `None` for everything else.
    pub preview_hash: Option<[u8; 32]>,
    /// The bytes were an animated image before the crush (header key 18): a silent loop.
    pub animation: bool,
    /// The thumbnail's content print (header key 25, plans/DEDUP.md), when there is a thumbnail
    /// and a print key: ingest prints it before storing, to find one already stored.
    pub thumb_print: Option<[u8; 32]>,
    /// The print of the bytes as uploaded (header key 26): what a second upload of the same file
    /// matches, whatever the crush made of them.
    pub source_print: Option<[u8; 32]>,
}

/// Save one version of a document: body into the file layer, header onto the notes chain.
/// Returns the new version's hash (the client's next `parents` entry).
///
/// **The no-op bounce**: an ordinary save (exactly one parent) whose body fingerprint and title
/// both match that parent writes nothing and returns the parent's hash - the chain never grows
/// for a save that adds no words. The client's dirty check should prevent most of these; the
/// bounce is the node-side floor under impolite clients. (A save matching a *deeper* ancestor is
/// NOT bounced: an edit-then-revert is a real event the user performed, and its parent differs.)
pub async fn save_version(
    db: &Db,
    signer: &SigningKey,
    keys: &EpochKeys,
    files: &FileStore,
    save: Save,
) -> Result<[u8; 32], AppError> {
    let body_hash = DocHeaderPlain::body_hash(&save.doc_id, &save.body);
    let (epoch, epoch_key) =
        keys.current().ok_or_else(|| AppError::Internal(anyhow!("no epoch key to write under")))?;

    // Two point lookups, never the document's history (2026-10-03). This once threaded the
    // whole notebook (until 2026-08-10), then the whole document - every version it ever had,
    // decoded and threaded on the path a person is waiting on, so an autosaving note or drawing
    // saved slower the longer it lived. A save asks two things of its history - is the parent
    // this very save, and has this body been stored before - and both are column reads on
    // `doc_versions`. The fold (`catch_up`) is watermarked and incremental, and puts every
    // version where these reads look.
    catch_up(db, keys).await?;

    // The no-op bounce: an ordinary save whose fingerprint, title, AND format match its own
    // parent. Format participates because conversion (plaintext → marquee, same bytes) is a
    // real save - a bounce that ignored it would silently swallow the explicit act the format
    // doctrine promises (NOTES_APP: reinterpretation arrives via this field).
    if let [parent] = save.parents.as_slice() {
        let held: Option<(Vec<u8>, String, Option<i64>)> = db
            .fetch_optional(
                "SELECT body_hash, title, format FROM doc_versions WHERE entry_hash = ?1 AND doc_id = ?2",
                (parent.to_vec(), save.doc_id.to_vec()),
            )
            .await
            .context("reading a save's parent")
            .map_err(AppError::Internal)?;
        if let Some((parent_body, parent_title, parent_format)) = held {
            if parent_body == body_hash
                && parent_title == save.title
                && parent_format.map(|f| f as u64) == save.format.to_wire()
            {
                return Ok(*parent);
            }
        }
    }

    // Blob reuse: identical content ANYWHERE in this document's history (a revert, an edit
    // walked back) points at the existing blob instead of encrypting a fresh ciphertext - the
    // fingerprint proves equality without touching the bytes, so the storage that random-nonce
    // encryption "cost" comes back exactly where the encrypted headers can vouch for it.
    // (Scoped to one document by construction: body_hash is doc_id-keyed.)
    // A fresh put is HELD (`files::Put`) until the append below has landed the header that
    // names it - the reaper's blind spot between a blob and its row.
    let reused: Option<(Vec<u8>,)> = db
        .fetch_optional(
            "SELECT file_hash FROM doc_versions WHERE doc_id = ?1 AND body_hash = ?2 LIMIT 1",
            (save.doc_id.to_vec(), body_hash.to_vec()),
        )
        .await
        .context("looking for this body among the document's versions")
        .map_err(AppError::Internal)?;
    let reused: Option<[u8; 32]> = reused.and_then(|(h,)| h.try_into().ok());
    // Then anywhere in the persona's private lane (plans/DEDUP.md): the same bytes under another
    // document - the meme in fifty notes, the cover on every track - name the blob already
    // stored, found by the body's content print.
    let body_print = keys.print_key().map(|k| content_print(&k, &save.body));
    let reused = match (reused, body_print) {
        (Some(existing), _) => Some(existing),
        (None, Some(print)) => held_print(db, files, Printed::Body, &print).await?,
        (None, None) => None,
    };
    let (file_hash, held_body) = match reused {
        Some(existing) => (existing, None),
        None => {
            let put = files.put_encrypted(epoch, &epoch_key, &save.body).await?;
            (*put.hash.as_bytes(), Some(put))
        }
    };

    let header = DocHeaderPlain {
        im: false,
        dated_ms: None,
        trusted_only: false,
        settled: false,
        doc_id: save.doc_id,
        parents: save.parents,
        file_hash,
        body_hash,
        title: save.title,
        format: save.format.to_wire(),
        width: save.media.as_ref().and_then(|m| m.width),
        height: save.media.as_ref().and_then(|m| m.height),
        duration_ms: save.media.as_ref().and_then(|m| m.duration_ms),
        thumb_hash: save.media.as_ref().and_then(|m| m.thumb_hash),
        preview_hash: save.media.as_ref().and_then(|m| m.preview_hash),
        animation: save.media.as_ref().is_some_and(|m| m.animation),
        part_of: None, // a private document is nobody's page; the book is a public fact
        refs: save.refs,
        genesis_ms: None, // a PUBLIC anchor: how old a post is, for keeping its copies current
        reply_to: None, // replies are public speech; the link enters at publish (PROJECT_PLAN's Replies)
        thread_root: None,
        sealed_title: None,
        seal_of: None,
        onward: false,
        prints: ContentPrints {
            body: body_print,
            thumb: save.media.as_ref().and_then(|m| m.thumb_print),
            source: save.media.as_ref().and_then(|m| m.source_print),
        },
    };
    let record = encrypt_doc_header(epoch, &epoch_key, &header)?;
    let payload = record
        .encode()
        .map_err(|e| AppError::Internal(anyhow!("encoding doc header record: {e}")))?;
    let signed = crate::record::imaol::append(
        db,
        signer,
        service::DOCUMENTS_PRIVATE,
        entry_type::DOC_HEADER,
        Payload::Inline(payload),
    )
    .await?;
    // The row is in; the ledger carries the body from here.
    drop(held_body);
    Ok(*signed.hash())
}

/// Which of a private version's blobs a content print names (plans/DEDUP.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Printed {
    /// The body: `body_print` → `file_hash`.
    Body,
    /// The thumbnail: `thumb_print` → `thumb_hash`.
    Thumb,
}

/// A blob this persona already stores with these bytes, by its content print - the private
/// lane's dedup (plans/DEDUP.md). A match counts only when the blob is complete in this node's
/// store: another device's version can name a blob this one hasn't fetched yet, and naming it
/// would leave the new version without its bytes here. No hold is needed for a hit: the row that
/// matched names the blob, every `doc_versions` row is in the reaper's live set (`blob_refs`),
/// and a deleted document's versions are kept - so a blob a print finds is never swept.
pub async fn held_print(
    db: &Db,
    files: &FileStore,
    printed: Printed,
    print: &[u8; 32],
) -> Result<Option<[u8; 32]>, AppError> {
    let sql = match printed {
        Printed::Body => {
            "SELECT DISTINCT file_hash FROM doc_versions WHERE body_print = ?1 AND lane = 'private'"
        }
        Printed::Thumb => {
            "SELECT DISTINCT thumb_hash FROM doc_versions
             WHERE thumb_print = ?1 AND lane = 'private' AND thumb_hash IS NOT NULL"
        }
    };
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all(sql, (print.to_vec(),))
        .await
        .context("looking for a stored file by its print")
        .map_err(AppError::Internal)?;
    for (hash,) in rows {
        let hash = hash32(&hash)?;
        if files.has(iroh_blobs::Hash::from_bytes(hash)).await {
            return Ok(Some(hash));
        }
    }
    Ok(None)
}

/// The live documents whose current version came from an upload of exactly these bytes - by the
/// upload's content print (header key 26, plans/DEDUP.md) - oldest first. Current version only:
/// a document whose file was since replaced is no longer "that file". Deleted documents are the
/// caller's to drop (their versions stay, as every version does).
pub async fn uploaded_as(
    db: &Db,
    keys: &EpochKeys,
    print: &[u8; 32],
) -> Result<Vec<([u8; 16], String)>, AppError> {
    catch_up(db, keys).await?;
    let rows: Vec<(Vec<u8>, String)> = db
        .fetch_all(
            "SELECT h.doc_id, h.title FROM doc_versions v JOIN doc_heads h ON h.entry_hash = v.entry_hash
             WHERE v.source_print = ?1 AND v.lane = 'private'
             ORDER BY h.genesis_ms, h.doc_id",
            (print.to_vec(),),
        )
        .await
        .context("looking for an upload by its print")
        .map_err(AppError::Internal)?;
    rows.into_iter().map(|(id, title)| Ok((hash16(&id)?, title))).collect()
}

/// Retitle a document without touching its words or media: a new version whose header copies
/// the display head's content pointers verbatim - no bytes are read, re-encrypted, or stored
/// (blob reuse by construction) - under the new title, parented on every logical head (a
/// diverged doc settles into the retitle, the display head's content winning: the same shape a
/// manual merge-save takes). Exists for renaming a PROCESSED upload - the JSON save route
/// writes a text body and would clobber a media document into text; this path can't - but it
/// is equally sound for text docs.
pub async fn retitle(
    db: &Db,
    signer: &SigningKey,
    keys: &EpochKeys,
    doc_id: [u8; 16],
    title: &str,
) -> Result<[u8; 32], AppError> {
    rewrite_head(db, signer, keys, doc_id, HeadEdit::Title(title)).await
}

/// What a content-preserving version changes: its title, or its thumbnail - the blob and its print,
/// both `None` for none.
pub enum HeadEdit<'a> {
    Title(&'a str),
    Thumb { hash: Option<[u8; 32]>, print: Option<[u8; 32]> },
}

/// A media document's thumbnail, chosen (Curtis, 2026-10-11: a sound's cover picked beside its
/// fields): a new version like a retitle's, the same content under another thumbnail. Only a media
/// document has the slot - text and drawings have none to choose.
pub async fn rethumb(
    db: &Db,
    signer: &SigningKey,
    keys: &EpochKeys,
    doc_id: [u8; 16],
    hash: Option<[u8; 32]>,
    print: Option<[u8; 32]>,
) -> Result<[u8; 32], AppError> {
    rewrite_head(db, signer, keys, doc_id, HeadEdit::Thumb { hash, print }).await
}

/// The thumbnail this document was made with - its first version's, what ingest drew or found -
/// and that thumbnail's print: what "back to its own" restores.
pub async fn born_thumb(
    db: &Db,
    keys: &EpochKeys,
    doc_id: [u8; 16],
) -> Result<(Option<[u8; 32]>, Option<[u8; 32]>), AppError> {
    catch_up(db, keys).await?;
    let doc = load_doc(db, &doc_id).await?;
    let Some(first) = doc.versions.values().find(|v| v.header.parents.is_empty()) else {
        return Ok((None, None));
    };
    Ok((first.header.thumb_hash, head_prints(db, &first.hash).await?.thumb))
}

/// A private document's current thumbnail and its print - what choosing that document as another's
/// thumbnail names, blob and all (nothing re-crushed or stored). `None` when it has none, isn't
/// here, or is on the public lane, whose plaintext blobs a private header can't name.
pub async fn private_thumb_of(
    db: &Db,
    keys: &EpochKeys,
    doc_id: [u8; 16],
) -> Result<Option<([u8; 32], Option<[u8; 32]>)>, AppError> {
    let Some(head) = heads_for(db, keys, &[doc_id]).await?.into_iter().next() else {
        return Ok(None);
    };
    let Some(thumb) = head.thumb_hash else { return Ok(None) };
    let row: Option<(String, Option<Vec<u8>>)> = db
        .fetch_optional(
            "SELECT lane, thumb_print FROM doc_versions WHERE entry_hash = ?1",
            (head.head.to_vec(),),
        )
        .await
        .context("reading a version's thumbnail")
        .map_err(AppError::Internal)?;
    match row {
        Some((lane, print)) if lane == "private" => {
            Ok(Some((thumb, print.as_deref().map(hash32).transpose()?)))
        }
        _ => Ok(None),
    }
}

async fn rewrite_head(
    db: &Db,
    signer: &SigningKey,
    keys: &EpochKeys,
    doc_id: [u8; 16],
    edit: HeadEdit<'_>,
) -> Result<[u8; 32], AppError> {
    let (epoch, epoch_key) =
        keys.current().ok_or_else(|| AppError::Internal(anyhow!("no epoch key to write under")))?;
    // One document's DAG, not the corpus's (see save_version's twin note). Retitle genuinely
    // needs the threading: `doc_heads` memoizes the resolved head and how MANY logical heads
    // there are, but the new version must parent on every logical head by hash, and only the
    // resolver knows those.
    catch_up(db, keys).await?;
    let doc = load_doc(db, &doc_id).await?;
    if doc.versions.is_empty() {
        return Err(AppError::NotFound(crate::msg!("idface.no-such-document", "no such document")));
    }
    let head = doc.display_head().ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "record.documents.the-document-has-no-version",
            "the document has no version yet (still processing?)"
        ))
    })?;
    let mut prints = head_prints(db, &head.hash).await?;
    let (title, thumb_hash) = match edit {
        HeadEdit::Title(title) => (title, head.header.thumb_hash),
        HeadEdit::Thumb { hash, print } => {
            let format = Format::from_wire(head.header.format);
            if format.is_mergeable_text() || format == Format::Drawing {
                return Err(AppError::BadRequest(crate::msg!(
                    "record.documents.only-media-has-a-thumbnail",
                    "only a picture, a sound or a video has a thumbnail to choose"
                )));
            }
            prints.thumb = print;
            (head.header.title.as_str(), hash)
        }
    };
    // The no-op bounce: nothing changed, nothing diverged to settle - the chain doesn't grow.
    if head.header.title == title
        && head.header.thumb_hash == thumb_hash
        && doc.logical_heads.len() == 1
    {
        return Ok(head.hash);
    }
    let header = DocHeaderPlain {
        im: false,
        dated_ms: None,
        trusted_only: false,
        settled: false,
        doc_id,
        parents: doc.logical_heads.clone(),
        file_hash: head.header.file_hash,
        body_hash: head.header.body_hash,
        title: title.to_string(),
        format: head.header.format,
        width: head.header.width,
        height: head.header.height,
        duration_ms: head.header.duration_ms,
        thumb_hash,
        preview_hash: head.header.preview_hash,
        animation: head.header.animation,
        part_of: head.header.part_of,
        refs: head.header.refs.clone(),
        reply_to: head.header.reply_to,
        thread_root: head.header.thread_root,
        genesis_ms: head.header.genesis_ms,
        sealed_title: None,
        seal_of: None,
        onward: false,
        prints,
    };
    let record = encrypt_doc_header(epoch, &epoch_key, &header)?;
    let payload = record
        .encode()
        .map_err(|e| AppError::Internal(anyhow!("encoding doc header record: {e}")))?;
    let signed = crate::record::imaol::append(
        db,
        signer,
        service::DOCUMENTS_PRIVATE,
        entry_type::DOC_HEADER,
        Payload::Inline(payload),
    )
    .await?;
    Ok(*signed.hash())
}

/// A stored version's content prints, read off its `doc_versions` row - what a version that
/// copies another's content pointers (a retitle) carries forward with them, so the newest
/// version still says what its blobs hold. Not part of [`version_from_row`]'s rehydration,
/// which only the resolver and readers use.
async fn head_prints(db: &Db, version: &[u8; 32]) -> Result<ContentPrints, AppError> {
    type PrintsRow = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);
    let row: Option<PrintsRow> = db
        .fetch_optional(
            "SELECT body_print, thumb_print, source_print FROM doc_versions WHERE entry_hash = ?1",
            (version.to_vec(),),
        )
        .await
        .context("reading a version's content prints")
        .map_err(AppError::Internal)?;
    let Some((body, thumb, source)) = row else { return Ok(ContentPrints::default()) };
    let print = |p: Option<Vec<u8>>| p.as_deref().map(hash32).transpose();
    Ok(ContentPrints { body: print(body)?, thumb: print(thumb)?, source: print(source)? })
}

/// Save a BORN-PUBLIC media document: crushed bytes to the public blob store, plaintext
/// header onto the POSTS lane. Tenant zero is the avatar; posts' prose follows the full
/// publication mint later (drafts are notes; this path is for things whose upload IS the
/// deliberate public act). No epoch, no encryption, no parents (v1: replace-by-new-doc; the
/// version DAG is there when public edits earn it).
#[allow(clippy::too_many_arguments)] // a twin IS these facts
pub async fn save_public_media(
    db: &Db,
    signer: &SigningKey,
    files: &crate::files::FileStore,
    title: &str,
    ingested: crate::media::Ingested,
    post_key: Option<[u8; 32]>,
    // Whose seal this twin wears when it is not its own author's: the post whose key
    // sealed it (a reply under its parent's seal, PROJECT_PLAN's Replies under the
    // author's seal). A twin cannot name the post that embeds it, so the mint says it.
    seal_of: Option<([u8; 32], [u8; 16])>,
    // And whether the post it rides may be passed along (Contact tags, ruling 7).
    onward: bool,
) -> Result<[u8; 16], AppError> {
    let doc_id = new_doc_id();
    // A trusted-only post's pictures seal under the SAME per-post key as its words
    // (PROJECT_PLAN's Post visibility: the twin's body AND its thumbnail - a small copy of a gated image
    // is the gated image), with the keyed plaintext fingerprint where the content hash
    // would have leaked one.
    let stored_body = match &post_key {
        Some(key) => crate::record::private::seal_post_body(key, &ingested.body)?,
        None => ingested.body.clone(),
    };
    let plain_body_hash = match &post_key {
        Some(_) => DocHeaderPlain::body_hash(&doc_id, &ingested.body),
        None => *crate::files::FileStore::public_hash(&ingested.body).as_bytes(),
    };
    // Both puts are HELD (`files::Put`) until the append below has landed the twin's header.
    let held_body = files.put_public(&stored_body).await.map_err(AppError::Internal)?;
    let mut held_thumb = None;
    if let Some(thumb) = &ingested.thumb_avif {
        let stored_thumb = match &post_key {
            Some(key) => crate::record::private::seal_post_body(key, thumb)?,
            None => thumb.clone(),
        };
        held_thumb = Some(files.put_public(&stored_thumb).await.map_err(AppError::Internal)?);
    }
    let thumb_hash = held_thumb.as_ref().map(|p| *p.hash.as_bytes());
    // A sealed twin's title is sealed too (ruling 5): a picture called "ultrasound" is
    // as personal as the post it belongs to. Sealed under the same post key, beside the
    // bytes, and blank on the public face.
    let (title, sealed_title) = match &post_key {
        Some(key) => {
            let sealed = (!title.trim().is_empty())
                .then(|| crate::record::private::seal_post_body(key, title.as_bytes()))
                .transpose()?;
            ("", sealed)
        }
        None => (title, None),
    };
    let header = DocHeaderPlain {
        im: false,
        dated_ms: None,
        doc_id,
        parents: vec![],
        file_hash: *held_body.hash.as_bytes(),
        // Public bodies are plaintext and content-addressed; sealed twins carry the keyed
        // plaintext fingerprint instead, the text mint's own rule.
        body_hash: plain_body_hash,
        title: title.to_string(),
        format: ingested.format.to_wire(),
        width: ingested.width,
        height: ingested.height,
        duration_ms: ingested.duration_ms,
        thumb_hash,
        preview_hash: None,
        animation: ingested.animation,
        part_of: None,    // a twin belongs to the page that embeds it, not to the book
        refs: Vec::new(), // media documents are leaves - they embed nothing
        genesis_ms: None, // and they never edit: absent genesis IS frozen-from-birth
        reply_to: None,   // media twins ride their post; the post carries the thread link
        thread_root: None,
        settled: false, // the post carries the wish; its media twins are plumbing
        trusted_only: post_key.is_some(),
        sealed_title,
        seal_of,
        onward,
        prints: Default::default(),
    };
    let payload = header
        .encode()
        .map_err(|e| AppError::Internal(anyhow!("encoding public doc header: {e}")))?;
    crate::record::imaol::append(
        db,
        signer,
        service::POSTS,
        entry_type::DOC_HEADER,
        Payload::Inline(payload),
    )
    .await?;
    Ok(doc_id)
}

/// One end of a thread link: (author root, doc id) - the shape the signed header carries.
pub type ThreadTarget = ([u8; 32], [u8; 16]);
/// A reply's two links, resolved: (parent, thread root) - PROJECT_PLAN's Replies's parent-plus-root.
pub type ReplyLinks = (ThreadTarget, ThreadTarget);

pub struct PublicText<'a> {
    /// Absent mints a new post (a public history of one); present re-publishes onto an
    /// existing one, parented on its head.
    pub onto: Option<([u8; 16], Vec<[u8; 32]>)>,
    pub title: &'a str,
    pub body: &'a str,
    pub format: Format,
    /// The public media documents this body embeds - the baked twin set, derived post-rewrite
    /// by the publish pre-pass (record::bake), so it names what a reader's renderer will
    /// actually ask for. In the SIGNED header so a fragment names its media from the entry
    /// alone, and no sweep ever parses foreign Marquee.
    pub refs: Vec<[u8; 16]>,
    /// The author's no-shares-no-replies wish (PROJECT_PLAN's Post visibility): set at publish, carried
    /// forward on re-publication like the reply link.
    pub settled: bool,
    /// Trusted readers only (PROJECT_PLAN's Post visibility slice 2): carried the same way.
    pub trusted_only: bool,
    /// The book this is a page of (PROJECT_PLAN's Books): set by a rollout, never by the feed's door.
    pub part_of: Option<[u8; 16]>,
    /// A two-person chat (CHAT.md, ruling 12): this room is an IM. Carried forward on
    /// re-publication like the room format - once an IM, always an IM.
    pub im: bool,
    /// The author's preferred date off the draft's `display_date` field (PUBLISH.md),
    /// re-read at every publish - a date change re-sorts the post.
    pub dated_ms: Option<i64>,
    /// The per-post key when `trusted_only` (slice 2b): the body is sealed under it and
    /// `file_hash` names the CIPHERTEXT; `body_hash` keeps the keyed plaintext
    /// fingerprint so trusted readers still verify the words against the signature.
    pub post_key: Option<[u8; 32]>,
    /// Whose seal these words wear when it is not this author's own: the post whose key
    /// seals them (a reply under its parent's seal). Absent for an ordinary sealed post.
    pub seal_of: Option<([u8; 32], [u8; 16])>,
    /// "People I trust, and onward" (Contact tags, ruling 7): the sealed post may be passed
    /// along, each sharer's node a key holder for the sharer's own trusted set.
    pub onward: bool,
    /// A reply's links, FIRST publication only: (parent, thread root), each (author root,
    /// doc id) - resolved by the publish path from the parent's own held header
    /// (PROJECT_PLAN's Replies). Ignored on re-publication, where the previous header's claims carry
    /// forward like genesis: an edit must not re-parent a conversation.
    pub reply: Option<ReplyLinks>,
}

/// Publish TEXT to the public lane: the body as a plaintext public blob, a header on POSTS.
/// The publication act's second half (the first is deciding to - see `publish`), and the
/// copy-don't-flip crossing itself: this MINTS a new artifact rather than moving one, so
/// nothing about a private note can become public by a flag going wrong.
///
/// `doc_id` and `parents` are the re-publish path: absent, the post is born (public history
/// of one); present, this is a further version of a post already published, parented on its
/// current head exactly like an ordinary save.
pub async fn save_public_text(
    db: &Db,
    signer: &SigningKey,
    files: &crate::files::FileStore,
    text: PublicText<'_>,
) -> Result<[u8; 16], AppError> {
    let PublicText {
        onto,
        title,
        body,
        format,
        refs,
        reply,
        settled,
        trusted_only,
        post_key,
        seal_of,
        onward,
        dated_ms,
        part_of,
        im,
    } = text;
    let mut format = format;
    // The post's age anchor, carried in the SIGNED header so a holder of only a copy knows how
    // long to keep it current (`fresh_window_ms`). A mint anchors at its own moment; a further
    // version carries the post's memoized genesis forward unchanged - an honest author's
    // genesis never moves.
    // A page stays a page across re-publication (PROJECT_PLAN's Books, ruling 4, 2026-09-05): the book
    // it belongs to is carried like the reply link, never re-supplied by the feed's door.
    let mut inherited_part_of: Option<[u8; 16]> = None;
    let (doc_id, parents, genesis_ms, reply_to, thread_root, settled, trusted_only, onward, im) =
        match onto {
            Some((id, parents)) => {
                // CARRIED from the previous header's own claim, never re-derived: the mint's
                // claim and the entry's stamp are minted milliseconds apart, so a re-derivation
                // (the chain's parentless minimum) would differ from the claim by those
                // milliseconds - and the shelf's drift check would then refuse every honest
                // edit as "genesis moved" (caught by five cascade tests on this slice's first
                // run). A header that predates the anchor starts one from the chain's value.
                let carried = match public_header_entry(db, &id).await? {
                    Some(entry) => match &entry.entry().payload {
                        ringtome_proto::Payload::Inline(payload) => {
                            DocHeaderPlain::decode(payload).ok().map(|h| {
                                (
                                    h.genesis_ms,
                                    h.reply_to,
                                    h.thread_root,
                                    h.settled,
                                    h.trusted_only,
                                    h.onward,
                                    h.part_of,
                                    h.format,
                                    h.im,
                                )
                            })
                        }
                        _ => None,
                    },
                    None => None,
                };
                let (
                    carried_genesis,
                    carried_reply,
                    carried_root,
                    carried_settled,
                    carried_trusted,
                    carried_onward,
                    carried_part_of,
                    carried_format,
                    carried_im,
                ) = carried.unwrap_or_default();
                inherited_part_of = carried_part_of;
                // Once a room, always a room (CHAT.md, ruling 1): the format is the post's
                // identity, carried like the reply link, whatever the draft says this time.
                if carried_format == Some(ringtome_proto::registry::doc_format::ROOM) {
                    format = Format::Room;
                }
                // ...and a mixtape a mixtape (plans/MIXTAPES.md).
                if carried_format == Some(ringtome_proto::registry::doc_format::MIXTAPE) {
                    format = Format::Mixtape;
                }
                let genesis = match carried_genesis {
                    Some(g) => g,
                    None => public_genesis(db, &id).await?.unwrap_or_else(crate::clock::now_ms),
                };
                // The reply link is CARRIED like genesis, never re-supplied: what a post replies
                // to is a fact of its first publication (PROJECT_PLAN's Replies), and a re-publication that
                // could re-parent would let an edit move a reply under a different conversation.
                // The wish is carried like genesis - but a fresh request during the edit
                // window may still change the author's mind (their post, their door).
                (
                    id,
                    parents,
                    genesis,
                    carried_reply,
                    carried_root,
                    settled || carried_settled,
                    trusted_only || carried_trusted,
                    onward || carried_onward,
                    // Once an IM, always an IM (ruling 12): the pair's chat cannot be
                    // re-published into an ordinary room, where it could be closed or shared.
                    im || carried_im,
                )
            }
            None => {
                let (reply_to, thread_root) = match reply {
                    Some((parent, root)) => (Some(parent), Some(root)),
                    None => (None, None),
                };
                (
                    new_doc_id(),
                    vec![],
                    crate::clock::now_ms(),
                    reply_to,
                    thread_root,
                    settled,
                    trusted_only,
                    onward,
                    im,
                )
            }
        };
    // A trusted-only body is SEALED at mint (PROJECT_PLAN's Post visibility slice 2b): the ciphertext is
    // what the store holds and the blob lane spreads - harmless anywhere - and the key is
    // the gated thing. `file_hash` names the ciphertext; `body_hash` keeps the keyed
    // plaintext fingerprint (the private lane's rainbow-table-proof shape), so a trusted
    // reader still verifies the words against the signed header.
    let (stored, body_hash) = if trusted_only {
        let key = post_key.ok_or_else(|| {
            AppError::Internal(anyhow!("a trusted-only mint arrived without its key"))
        })?;
        (
            crate::record::private::seal_post_body(&key, body.as_bytes())?,
            DocHeaderPlain::body_hash(&doc_id, body.as_bytes()),
        )
    } else {
        (
            body.as_bytes().to_vec(),
            *crate::files::FileStore::public_hash(body.as_bytes()).as_bytes(),
        )
    };
    // HELD (`files::Put`) until the append below has landed the header that names it.
    let held_body = files.put_public(&stored).await.map_err(AppError::Internal)?;
    // The sealed title (PROJECT_PLAN's Replies under the author's seal, ruling 5): a sealed
    // post's public header carries no title. The words the reader would see are sealed
    // under the same post key, with their own nonce, and ride the header beside the body -
    // so the BODY stays byte-exactly what the author wrote, in every format (a plaintext
    // post is still plain text), and no surface has to strip anything.
    let (title, sealed_title) = if trusted_only {
        let key = post_key.ok_or_else(|| {
            AppError::Internal(anyhow!("a trusted-only mint arrived without its key"))
        })?;
        let sealed = (!title.trim().is_empty())
            .then(|| crate::record::private::seal_post_body(&key, title.as_bytes()))
            .transpose()?;
        ("", sealed)
    } else {
        (title, None)
    };
    let header = DocHeaderPlain {
        doc_id,
        parents,
        file_hash: *held_body.hash.as_bytes(),
        // Public bodies are plaintext and content-addressed: the file hash IS the body's
        // honest fingerprint. Sealed bodies carry the keyed plaintext fingerprint instead.
        body_hash,
        title: title.to_string(),
        sealed_title,
        format: format.to_wire(),
        width: None,
        height: None,
        duration_ms: None,
        thumb_hash: None,
        preview_hash: None,
        refs,
        genesis_ms: Some(genesis_ms),
        reply_to,
        thread_root,
        settled,
        trusted_only,
        dated_ms,
        animation: false, // words, never a loop
        im,
        part_of: part_of.or(inherited_part_of),
        seal_of,
        onward,
        prints: Default::default(),
    };
    let payload = header
        .encode()
        .map_err(|e| AppError::Internal(anyhow!("encoding public doc header: {e}")))?;
    crate::record::imaol::append(
        db,
        signer,
        service::POSTS,
        entry_type::DOC_HEADER,
        Payload::Inline(payload),
    )
    .await?;
    Ok(doc_id)
}

/// What a publish carries beside the words (PROJECT_PLAN's Post visibility, PUBLISH.md):
/// the two wishes and the preferred date, resolved by the handler from the request and the
/// draft, and threaded as one value through the bake pass to the mint.
#[derive(Clone, Copy, Debug, Default)]
pub struct PublishFlags {
    pub settled: bool,
    pub trusted_only: bool,
    /// The post whose key seals this one, when that is not this author's own: a reply
    /// under its parent's seal (PROJECT_PLAN's Replies under the author's seal). The
    /// header states it so every door - and a media twin, which cannot name the post that
    /// embeds it - knows whose trust opens the bytes.
    pub seal_of: Option<([u8; 32], [u8; 16])>,
    /// "People I trust, and onward" (Contact tags, ruling 7), on the post and its twins.
    pub onward: bool,
    pub dated_ms: Option<i64>,
    /// The book this publish is a page of (PROJECT_PLAN's Books, ruling 4); the rollout sets it.
    pub part_of: Option<[u8; 16]>,
    /// A ROOM (CHAT.md, ruling 1): the Marquee draft publishes with the `room` format, its
    /// title the room's name. Carried on re-publication: once a room, always a room.
    pub room: bool,
    /// An IM (CHAT.md, ruling 12): a room sealed to exactly one other person, which nobody
    /// mutes, closes, deletes or passes along, and which both parties keep whole.
    pub im: bool,
    /// A MIXTAPE (plans/MIXTAPES.md): the draft's embedded sounds publish as the post's tracks,
    /// and the post's body is their list. Carried on re-publication, as a room's format is.
    pub mixtape: bool,
}

/// The draft's `display_date` claim as the header's stamp (PUBLISH.md). The claim is in the
/// AUTHOR's local time - `tz_offset_min` is the browser's `getTimezoneOffset()` at publish
/// (minutes to add to local to reach UTC). "YYYY-MM-DDTHH:MM[:SS]" is that local wall-clock.
/// A bare "YYYY-MM-DD" is a DAY, and the time within it is the publication's own local
/// time-of-day (Curtis, 2026-09-02: backdating a Friday-8PM post by three days makes it
/// Tuesday 8PM, not Tuesday midnight). Anything else is no claim.
pub fn claimed_ms(iso: &str, now_ms: i64, tz_offset_min: i32) -> Option<i64> {
    let offset_ms = i64::from(tz_offset_min) * 60_000;
    let (date_utc_midnight, time) = claimed_parts(iso)?;
    const DAY: i64 = 86_400_000;
    let tod_ms = match time {
        Some(t) => t,
        None => (now_ms - offset_ms).rem_euclid(DAY), // the local time-of-day right now
    };
    Some(date_utc_midnight + tod_ms + offset_ms)
}

/// The civil date as UTC midnight ms, and the wall-clock time-of-day in ms when the claim
/// carried one.
fn claimed_parts(iso: &str) -> Option<(i64, Option<i64>)> {
    let s = iso.trim();
    let (date, time) = match s.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut parts = date.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let tod: Option<i64> = match time {
        None => None,
        Some(t) => {
            let mut tp = t.trim_end_matches('Z').split(':');
            let hh: i64 = tp.next()?.parse().ok()?;
            let mm: i64 = tp.next()?.parse().ok()?;
            let ss: i64 = tp.next().map(|x| x.parse().unwrap_or(0)).unwrap_or(0);
            if !(0..24).contains(&hh) || !(0..60).contains(&mm) {
                return None;
            }
            Some((hh * 3_600 + mm * 60 + ss) * 1_000)
        }
    };
    // Days from civil (Howard Hinnant's algorithm), then to ms.
    let (y, m, d) = (y, m as i64, d as i64);
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400_000, tod))
}

/// One public document, as the serving surfaces list it. Public-lane facts only - there is
/// no such thing as a private fact here, by construction.
pub struct PublicDoc {
    /// The thread links, hex (author root, doc id) - straight off the folded header
    /// (PROJECT_PLAN's Replies slice 1). `None` = not a reply.
    pub reply_to: Option<(String, String)>,
    pub thread_root: Option<(String, String)>,
    pub doc_id: [u8; 16],
    pub title: String,
    pub format: Option<u64>,
    /// When it was FIRST said: the earliest version's claimed stamp. The shelf's order, and
    /// the post's date - a re-publication is the same post with better words, not a new one,
    /// and it does not move.
    pub genesis_ms: i64,
    /// When it last changed. Reported, never sorted by.
    pub head_ms: i64,
    pub thumb_hash: Option<[u8; 32]>,
    /// The author's no-shares-no-replies wish (PROJECT_PLAN's Post visibility), off the signed header.
    pub settled: bool,
    /// Trusted readers only (PROJECT_PLAN's Post visibility): the body is gated; this face is not.
    pub trusted_only: bool,
    /// Sealed, and may be passed along (Contact tags, ruling 7): the share button shows, and a
    /// sharer's own trust opens the seal one hop further.
    pub onward: bool,
    /// The author's preferred date (PUBLISH.md): what the post sorts and reads by.
    pub dated_ms: Option<i64>,
    /// The book this is a page of (header key 19): pages stay off shelves and feeds - the
    /// book is what lists them.
    pub part_of: Option<[u8; 16]>,
}

impl PublicDoc {
    /// The stamp every surface sorts and displays by: the preferred date when the author
    /// claimed one, else the day it was said.
    pub fn display_ms(&self) -> i64 {
        self.dated_ms.unwrap_or(self.genesis_ms)
    }
}

/// Every blob hash this identity's documents reference, both lanes - the reaper's mark for one
/// held database. Reads the FOLD (`doc_versions`), which the chain keeps for every version
/// forever, so an author's own history protects its bytes for exactly as long as the rows
/// stand. STRICT like its shelf twin: a malformed hash aborts the caller's whole run.
pub async fn blob_refs(db: &Db, keys: Option<&EpochKeys>) -> Result<Vec<[u8; 32]>, AppError> {
    // FOLD FIRST, or the mark lies: a save puts its blob and appends its entry, and the
    // doc_versions row only materializes on the next read - a window in which the blob has no
    // row to protect it. Seven integration tests found this inside one CI run when the reaper
    // first went live (2026-08-14): fresh posts' bodies reaped out from under the publish.
    // Public lane keylessly for every held chain; the private lane wherever this node holds
    // the keys (elsewhere, private bodies are never fetched keyless, so there is nothing of
    // theirs in the store to protect).
    catch_up_public_lane(db).await?;
    if let Some(keys) = keys {
        catch_up(db, keys).await?;
    }
    // Every version's blobs, public and private alike. A public post's superseded versions were
    // once reaped a day after its genesis, when the head could no longer move (2026-08-15); now a
    // post edits forever and its history is a page (`/history`, 2026-10-02), so what it said is
    // kept as the private lane's notes always kept theirs.
    type Row = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);
    let rows: Vec<Row> = db
        .fetch_all("SELECT file_hash, thumb_hash, preview_hash FROM doc_versions", ())
        .await
        .context("reading a held identity's blob references")
        .map_err(AppError::Internal)?;
    let mut out = Vec::new();
    for (file, thumb, preview) in rows {
        for bytes in [Some(file), thumb, preview].into_iter().flatten() {
            out.push(hash32(&bytes)?);
        }
    }
    Ok(out)
}

/// One post off the public shelf, by id - the permalink's read (2026-08-25). Same filters
/// as the page: public lane only (a draft is not a post), text formats, retractions leave
/// this surface too, and a quarantined persona answers nothing. `None` is "no such post
/// HERE", which deliberately covers never-was, private, and taken-down alike.
pub async fn public_doc(db: &Db, doc_id: &[u8; 16]) -> Result<Option<PublicDoc>, AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok(None);
    }
    let text_only = format!(
        "(format IS NULL OR format IN ({}, {}, {}, {}))",
        doc_format::MARQUEE,
        doc_format::BOOK,
        doc_format::ROOM,
        doc_format::MIXTAPE
    );
    let not_retracted = "doc_id NOT IN (SELECT doc_id FROM public_retractions)";
    type Row = (
        Vec<u8>,
        String,
        Option<i64>,
        i64,
        i64,
        Option<Vec<u8>>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
        Option<i64>,
        Option<Vec<u8>>,
    );
    let row: Option<Row> = db
        .fetch_optional(
            &format!(
                "SELECT doc_id, title, format, genesis_ms, head_ms, thumb_hash,
                        reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled,
                        trusted_only, onward, dated_ms, part_of
                 FROM doc_heads
                 WHERE lane = 'public' AND doc_id = ? AND {text_only} AND {not_retracted}"
            ),
            (doc_id.to_vec(),),
        )
        .await
        .map_err(AppError::Internal)?;
    match row {
        None => Ok(None),
        Some((
            doc_id,
            title,
            format,
            genesis_ms,
            head_ms,
            thumb_hash,
            rr,
            rd,
            tr,
            td,
            settled,
            trusted_only,
            onward,
            dated_ms,
            part_of,
        )) => Ok(Some(PublicDoc {
            settled: settled != 0,
            trusted_only: trusted_only != 0,
            onward: onward != 0,
            dated_ms,
            part_of: part_of.as_deref().map(hash16).transpose()?,
            reply_to: rr.zip(rd),
            thread_root: tr.zip(td),
            doc_id: doc_id
                .try_into()
                .map_err(|_| AppError::Internal(anyhow!("corrupt doc_id in doc_heads")))?,
            title,
            format: format.map(|f| f as u64),
            genesis_ms,
            head_ms,
            thumb_hash: match thumb_hash {
                Some(t) => Some(hash32(&t)?),
                None => None,
            },
        })),
    }
}

/// The public shelf's REPLY rows only - the replies memo's fold input (replies.rs).
/// Bounded O(this author's replies): the reply columns select, nothing pages, and the
/// consumer is a whole-slice memo rewrite in the subscriptions mold.
pub async fn public_replies(
    db: &Db,
) -> Result<Vec<([u8; 16], (String, String), (String, String), i64)>, AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok(Vec::new());
    }
    type Row = (Vec<u8>, i64, String, String, Option<String>, Option<String>);
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT doc_id, genesis_ms, reply_to_root, reply_to_doc,
                    thread_root_root, thread_root_doc
             FROM doc_heads
             WHERE lane = 'public' AND reply_to_root IS NOT NULL
               AND doc_id NOT IN (SELECT doc_id FROM public_retractions)",
            (),
        )
        .await
        .context("listing public replies")
        .map_err(AppError::Internal)?;
    let mut out = Vec::new();
    for (doc_id, genesis_ms, pa, pd, tr, td) in rows {
        let doc_id: [u8; 16] = doc_id
            .try_into()
            .map_err(|_| AppError::Internal(anyhow!("corrupt doc_id in doc_heads")))?;
        let parent = (pa, pd);
        let root = match (tr, td) {
            (Some(r), Some(d)) => (r, d),
            _ => parent.clone(),
        };
        out.push((doc_id, parent, root, genesis_ms));
    }
    Ok(out)
}

/// Was this document published and then taken down here (`public_retractions`)? A page asked for
/// it answers "gone" rather than "never was" (plans/CRAWLING.md: a 410, so a search engine lets
/// the address go).
pub async fn was_retracted(db: &Db, doc_id: &[u8; 16]) -> Result<bool, AppError> {
    catch_up_public_lane(db).await?;
    let row: Option<(i64,)> = db
        .fetch_optional(
            "SELECT 1 FROM public_retractions WHERE doc_id = ?1 LIMIT 1",
            (doc_id.as_slice(),),
        )
        .await
        .context("reading whether a document was taken down")
        .map_err(AppError::Internal)?;
    Ok(row.is_some())
}

/// Everything this identity has published, newest first. Keyless: the anonymous face and the
/// stranger's JSON both read it without an epoch key in sight.
pub async fn public_docs(
    db: &Db,
    after: Option<(i64, [u8; 16])>,
    limit: i64,
) -> Result<Vec<PublicDoc>, AppError> {
    shelf(db, after, limit, Shelf::Everything).await
}

/// [`public_docs`] without a book's pages (PROJECT_PLAN's Books, ruling 4: the book lists them),
/// left out in SQL so a page of posts is a full page. Every shelf that shows posts as posts reads
/// this one (Curtis, 2026-10-15): they used to read [`public_docs`] and drop the pages after, so
/// a 20-page book filled the profile's 21-row ask, six posts were left, and "more" - counted
/// after the drop - said there was nothing else.
pub async fn public_posts(
    db: &Db,
    after: Option<(i64, [u8; 16])>,
    limit: i64,
) -> Result<Vec<PublicDoc>, AppError> {
    shelf(db, after, limit, Shelf::Posts).await
}

/// [`public_posts`] without the trusted-only ones: the shelf as a stranger with no seal open
/// to them reads it (RSS), left out in SQL for the same full pages.
pub async fn public_open_posts(
    db: &Db,
    after: Option<(i64, [u8; 16])>,
    limit: i64,
) -> Result<Vec<PublicDoc>, AppError> {
    shelf(db, after, limit, Shelf::OpenPosts).await
}

/// Which of the public lane a shelf reads.
enum Shelf {
    Everything,
    Posts,
    OpenPosts,
}

/// One page of the public shelf, newest first.
///
/// KEYSET, not offset: the cursor is the last row you were shown, `(genesis_ms, doc_id)`, and
/// the page starts strictly after it in the same order the query sorts by. A shelf that grows
/// at the head while someone reads down it is the ordinary case here - posting is the whole
/// point of the lane - and an offset would quietly skip a row for every arrival.
///
/// Ordered by GENESIS, not by head: a post is dated when it was first said, and editing it is
/// not saying it again. That is the display rule, and it pays a second time here - the sort key
/// is now immutable, so a re-publication mid-read can no longer shuffle a row across a page
/// boundary. The reader still dedupes, which costs nothing and covers the remaining honest
/// case: a post published while the reader was between pages.
///
/// TEXT ONLY: the shelf lists posts, and a post is something written. Published media
/// documents live in the same lane - baking mints them there so posts can embed them - but
/// they are ingredients, linked into posts and served as bytes, never listed as posts
/// themselves (a feed row of raw AVIF bytes rendered as text was the field version of this
/// mistake). The filter is here, at the query, rather than in each display: this one shelf
/// feeds the /id posts view, its pager, AND fanout's journaling into readers' feeds - and
/// filtering in SQL keeps keyset pages full instead of mysteriously short. An unknown future
/// format is hidden too: better absent than binary shown as text.
async fn shelf(
    db: &Db,
    after: Option<(i64, [u8; 16])>,
    limit: i64,
    which: Shelf,
) -> Result<Vec<PublicDoc>, AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok(Vec::new());
    }
    // NULL is plaintext (absent on the wire); the only other text format is marquee.
    let text_only = format!(
        "(format IS NULL OR format IN ({}, {}, {}, {}))",
        doc_format::MARQUEE,
        doc_format::BOOK,
        doc_format::ROOM,
        doc_format::MIXTAPE
    );
    // Retracted documents leave THIS shelf too (2026-08-14). `public_doc_ids` had the filter
    // from the day tombstones landed, and every feed reconciliation inherited it - but this
    // query is what the anonymous /id surfaces actually page, so a takedown vanished from
    // every reader's feed while remaining listed on the author's own public page. In SQL
    // rather than post-filtered, per this file's own doctrine: keyset pages stay full. A book's
    // pages leave [`public_posts`]' shelf the same way, for the same reason, and sealed posts
    // leave [`public_open_posts`]'.
    let not_retracted = format!(
        "doc_id NOT IN (SELECT doc_id FROM public_retractions){}",
        match which {
            Shelf::Everything => "",
            Shelf::Posts => " AND part_of IS NULL",
            Shelf::OpenPosts => " AND part_of IS NULL AND trusted_only = 0",
        }
    );
    type Row = (
        Vec<u8>,
        String,
        Option<i64>,
        i64,
        i64,
        Option<Vec<u8>>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
        Option<i64>,
        Option<Vec<u8>>,
    );
    let columns = "doc_id, title, format, genesis_ms, head_ms, thumb_hash, \
                   reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled, \
                   trusted_only, onward, dated_ms, part_of";
    let rows: Vec<Row> = match after {
        None => {
            db.fetch_all(
                &format!(
                    "SELECT {columns} FROM doc_heads
                     WHERE lane = 'public' AND {text_only} AND {not_retracted}
                     ORDER BY COALESCE(dated_ms, genesis_ms) DESC, doc_id LIMIT ?"
                ),
                (limit,),
            )
            .await
        }
        Some((ms, doc)) => {
            db.fetch_all(
                &format!(
                    "SELECT {columns} FROM doc_heads
                     WHERE lane = 'public' AND {text_only} AND {not_retracted}
                       AND (COALESCE(dated_ms, genesis_ms) < ?
                            OR (COALESCE(dated_ms, genesis_ms) = ? AND doc_id > ?))
                     ORDER BY COALESCE(dated_ms, genesis_ms) DESC, doc_id LIMIT ?"
                ),
                (ms, ms, doc.to_vec(), limit),
            )
            .await
        }
    }
    .context("listing public documents")
    .map_err(AppError::Internal)?;
    rows.into_iter().map(public_doc_from_row).collect()
}

/// Every live room on the public shelf (2026-09-27): the chats column's own rooms, whatever
/// else has been posted since - it used to take the newest 500 public posts and keep the rooms
/// among them, so a busy poster's older rooms left their own chats list.
pub async fn public_rooms(db: &Db) -> Result<Vec<PublicDoc>, AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok(Vec::new());
    }
    let rows: Vec<PublicDocRow> = db
        .fetch_all(
            "SELECT doc_id, title, format, genesis_ms, head_ms, thumb_hash, \
                    reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled, \
                    trusted_only, onward, dated_ms, part_of
             FROM doc_heads
             WHERE lane = 'public' AND format = ?1 AND doc_id NOT IN (SELECT doc_id FROM public_retractions)
             ORDER BY COALESCE(dated_ms, genesis_ms) DESC, doc_id",
            (doc_format::ROOM as i64,),
        )
        .await
        .context("listing public rooms")
        .map_err(AppError::Internal)?;
    rows.into_iter().map(public_doc_from_row).collect()
}

/// One `doc_heads` row as the shelf reports it - shared by every shelf read so the column
/// list and its decoding cannot drift apart.
type PublicDocRow = (
    Vec<u8>,
    String,
    Option<i64>,
    i64,
    i64,
    Option<Vec<u8>>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    i64,
    Option<i64>,
    Option<Vec<u8>>,
);

fn public_doc_from_row(row: PublicDocRow) -> Result<PublicDoc, AppError> {
    let (
        doc_id,
        title,
        format,
        genesis_ms,
        head_ms,
        thumb_hash,
        rr,
        rd,
        tr,
        td,
        settled,
        trusted_only,
        onward,
        dated_ms,
        part_of,
    ) = row;
    Ok(PublicDoc {
        settled: settled != 0,
        trusted_only: trusted_only != 0,
        onward: onward != 0,
        dated_ms,
        part_of: part_of.as_deref().map(hash16).transpose()?,
        reply_to: rr.zip(rd),
        thread_root: tr.zip(td),
        doc_id: doc_id
            .try_into()
            .map_err(|_| AppError::Internal(anyhow!("corrupt doc_id in doc_heads")))?,
        title,
        format: format.map(|f| f as u64),
        genesis_ms,
        head_ms,
        thumb_hash: match thumb_hash {
            Some(t) => Some(hash32(&t)?),
            None => None,
        },
    })
}

/// The public shelf's DELTA: every live text post whose head moved at or past `since_ms`
/// (2026-08-28, the quadratic fold). `journal_for` used to page the whole shelf back to
/// `mark - edit_window` (the day posts once froze after) on every move - a day's worth of posts re-read per post, which is
/// the whole history under test-data's cadence. This is the same rows by their own
/// updated stamp, one indexed read the size of the delta. Ordered like the shelf so the
/// journal's rows land in the same order they would have.
pub async fn public_docs_updated_since(
    db: &Db,
    since_ms: i64,
    limit: i64,
) -> Result<Vec<PublicDoc>, AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok(Vec::new());
    }
    let text_only = format!(
        "(format IS NULL OR format IN ({}, {}, {}, {}))",
        doc_format::MARQUEE,
        doc_format::BOOK,
        doc_format::ROOM,
        doc_format::MIXTAPE
    );
    let not_retracted = "doc_id NOT IN (SELECT doc_id FROM public_retractions)";
    type Row = (
        Vec<u8>,
        String,
        Option<i64>,
        i64,
        i64,
        Option<Vec<u8>>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
        Option<i64>,
        Option<Vec<u8>>,
    );
    let columns = "doc_id, title, format, genesis_ms, head_ms, thumb_hash, \
                   reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled, \
                   trusted_only, onward, dated_ms, part_of";
    let rows: Vec<Row> = db
        .fetch_all(
            &format!(
                "SELECT {columns} FROM doc_heads
                 WHERE lane = 'public' AND {text_only} AND {not_retracted}
                   AND head_ms >= ?
                 ORDER BY COALESCE(dated_ms, genesis_ms) DESC, doc_id LIMIT ?"
            ),
            (since_ms, limit),
        )
        .await
        .context("reading the shelf's delta")
        .map_err(AppError::Internal)?;
    rows.into_iter().map(public_doc_from_row).collect()
}

/// How many live text posts the public shelf holds - the vanish gate's number
/// (`fanout::retract_vanished`): a shelf that only grew has nothing to reconcile.
pub async fn public_doc_count(db: &Db) -> Result<i64, AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok(0);
    }
    let row: Option<(i64,)> = db
        .fetch_optional(
            "SELECT COUNT(*) FROM doc_heads
             WHERE lane = 'public' AND doc_id NOT IN (SELECT doc_id FROM public_retractions)",
            (),
        )
        .await
        .context("counting the public shelf")
        .map_err(AppError::Internal)?;
    Ok(row.map_or(0, |(n,)| n))
}

/// The reply set's fingerprint - (how many live replies, newest head stamp) - so the two
/// folds that rewrite from it (the replies memo, the comment notices) can skip a POSTS
/// move that touched no reply (2026-08-28). A deletion drops the count; an edit moves the
/// stamp; a new reply does both.
pub async fn public_replies_fingerprint(db: &Db) -> Result<(i64, i64), AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok((0, 0));
    }
    let row: Option<(i64, Option<i64>)> = db
        .fetch_optional(
            "SELECT COUNT(*), MAX(head_ms) FROM doc_heads
             WHERE lane = 'public' AND reply_to_root IS NOT NULL
               AND doc_id NOT IN (SELECT doc_id FROM public_retractions)",
            (),
        )
        .await
        .context("fingerprinting the reply set")
        .map_err(AppError::Internal)?;
    Ok(row.map_or((0, 0), |(n, ms)| (n, ms.unwrap_or(0))))
}

/// Every public document's id, as the fold currently knows them - hex, because the one
/// consumer (feed retraction) compares against journal rows that store hex.
///
/// This is the reference set for reconciling DERIVED state after an eviction: a repudiation's
/// genesis cut deletes the disproven entries and `rebuild_views` refolds this table, so a
/// document that "was never them" simply isn't here anymore. The feed journal is NOT a view
/// over the log - it's a delivery memo - so it must be checked against this set instead of
/// healing itself.
pub async fn public_doc_ids(db: &Db) -> Result<std::collections::HashSet<String>, AppError> {
    catch_up_public_lane(db).await?;
    if quarantined(db).await? {
        return Ok(Default::default());
    }
    // Retracted documents leave the shelf, and this is the chokepoint that makes deletion
    // travel: `fanout::retract_vanished` reconciles every reader's journal against exactly this
    // set, so a withdrawn post disappears from followers' feeds on the next public move - and a
    // rebroadcaster's pin sees it the same way. Before the public tombstone existed, deleting a
    // post was a private fact and this set never changed.
    let retracted = retracted_doc_ids(db).await?;
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all("SELECT doc_id FROM doc_heads WHERE lane = 'public'", ())
        .await
        .context("listing public document ids")
        .map_err(AppError::Internal)?;
    Ok(rows.into_iter().map(|(id,)| hex::encode(id)).filter(|id| !retracted.contains(id)).collect())
}

/// Which public documents are withdrawn, as hex - the shelf's filter.
///
/// **A tombstone is final for its document id**, with no stamp comparison against the versions.
/// That is not a shortcut, it is the model: re-publishing after a delete mints a NEW document
/// id (PROJECT_PLAN - "the record is the record", and the recourse for a typo is
/// delete-and-repost), so "retracted, then published again under the same id" is not a state the
/// system produces. Finality also buys order-independence for free: whether a node folds the
/// header first or the tombstone first, both orders settle to withdrawn, forever.
pub(crate) async fn retracted_doc_ids(
    db: &Db,
) -> Result<std::collections::HashSet<String>, AppError> {
    let rows: Vec<(Vec<u8>,)> = db
        .fetch_all("SELECT doc_id FROM public_retractions", ())
        .await
        .context("reading public retractions")
        .map_err(AppError::Internal)?;
    Ok(rows.into_iter().map(|(id,)| hex::encode(id)).collect())
}

/// The equivocation quarantine, at the one chokepoint every public listing shares: while this
/// persona's store holds unresolved proof that a key double-signed a public chain (net::sync,
/// `equivocations`), the shelf presents NOTHING - neither branch is presented as
/// uncomplicated truth, and everything downstream follows for free: the /id posts view and
/// pager go empty, fan-out journals nothing new, and the feed retraction sweeps the rows
/// already delivered (they are a delivery memo; the vindicated page re-journals after the
/// crown adjudicates). Individual bodies stay fetchable by exact id - the quarantine is
/// about presentation, and the evidence handling needs the bytes to remain resolvable.
async fn quarantined(db: &Db) -> Result<bool, AppError> {
    crate::net::sync::has_public_equivocation(db).await.map_err(AppError::Internal)
}

/// A public document's display facts, for the anonymous serving routes: format and blob
/// hashes, lane-checked - a private doc_id asked for through the public door is a 404, never
/// a leak. Runs the fold first, keys only for the private half it may catch up alongside.
/// What `public_head` answers with: the display head's identity, format and blob hashes -
/// enough to serve its bytes, to parent a re-publication onto it, and to notice that a
/// re-publication would say nothing new.
pub struct PublicHead {
    pub head: [u8; 32],
    pub format: Option<u64>,
    pub file_hash: [u8; 32],
    pub thumb_hash: Option<[u8; 32]>,
    pub title: String,
    /// The display head's settled wish - so a re-publish that changes only the wish (a
    /// room's close, CHAT.md ruling 10) is a new version, not the same-words no-op.
    pub settled: bool,
}

type PublicHeadRow = (Vec<u8>, Option<i64>, Vec<u8>, Option<Vec<u8>>, String, i64);

/// A public post's memoized genesis claim - its age anchor, as `refresh_doc_heads`
/// derived it from the chain's parentless versions. `None` when the doc has no public head row.
pub async fn public_genesis(db: &Db, doc_id: &[u8; 16]) -> Result<Option<i64>, AppError> {
    catch_up_public_lane(db).await?;
    let row: Option<(i64,)> = db
        .fetch_optional(
            "SELECT genesis_ms FROM doc_heads WHERE doc_id = ?1 AND lane = 'public'",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading a post's genesis")
        .map_err(AppError::Internal)?;
    Ok(row.map(|(g,)| g))
}

/// What hrseAmp needs of a public document (plans/AUDIO.md): its format, title, length, whether it
/// has a thumbnail, and the documents its words embed - one read of its public head.
pub struct PublicMedia {
    pub format: Option<u64>,
    pub title: String,
    pub duration_ms: Option<i64>,
    pub has_thumb: bool,
    pub refs: Vec<[u8; 16]>,
}

pub async fn public_media(db: &Db, doc_id: &[u8; 16]) -> Result<Option<PublicMedia>, AppError> {
    catch_up_public_lane(db).await?;
    type Row = (Option<i64>, String, Option<i64>, Option<Vec<u8>>, Option<Vec<u8>>);
    let row: Option<Row> = db
        .fetch_optional(
            "SELECT h.format, h.title, v.duration_ms, h.thumb_hash, v.refs FROM doc_heads h
             JOIN doc_versions v ON v.entry_hash = h.entry_hash AND v.doc_id = h.doc_id
             WHERE h.doc_id = ?1 AND h.lane = 'public'
               AND h.doc_id NOT IN (SELECT doc_id FROM public_retractions)",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading a public document's media")
        .map_err(AppError::Internal)?;
    Ok(row.map(|(format, title, duration_ms, thumb, refs)| PublicMedia {
        format: format.map(|f| f as u64),
        title,
        duration_ms,
        has_thumb: thumb.is_some(),
        refs: refs.as_deref().map(decode_refs).unwrap_or_default(),
    }))
}

pub async fn public_head(db: &Db, doc_id: &[u8; 16]) -> Result<Option<PublicHead>, AppError> {
    catch_up_public_lane(db).await?;
    // A retracted document has no public head, full stop (filter added 2026-08-14, when the
    // take-it-down button became reachable and its first real use showed the gap): the head
    // row survives in doc_heads because the chain is the chain, but every caller here is
    // asking "what does this author currently say in public?" - the anonymous body route, the
    // share resolver, publish's re-parent, the fragment door - and for all of them a buried
    // post must answer as absence. Before this filter, a takedown cleared every feed on the
    // network while the author's own node kept serving the words to anyone at the direct URL.
    let row: Option<PublicHeadRow> = db
        .fetch_optional(
            "SELECT entry_hash, format, file_hash, thumb_hash, title, settled FROM doc_heads
             WHERE doc_id = ?1 AND lane = 'public'
               AND doc_id NOT IN (SELECT doc_id FROM public_retractions)",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading public doc head")
        .map_err(AppError::Internal)?;
    let Some((head, format, file_hash, thumb_hash, title, settled)) = row else {
        return Ok(None);
    };
    let file = hash32(&file_hash)?;
    let thumb = match thumb_hash {
        Some(t) => Some(hash32(&t)?),
        None => None,
    };
    Ok(Some(PublicHead {
        head: hash32(&head)?,
        format: format.map(|f| f as u64),
        file_hash: file,
        thumb_hash: thumb,
        title,
        settled: settled != 0,
    }))
}

/// Mint a fresh document id. 16 random bytes; identity is the id, collision is negligible.
pub fn new_doc_id() -> [u8; 16] {
    use rand::Rng;
    let mut id = [0u8; 16];
    crate::random::OsRng.fill_bytes(&mut id);
    id
}

// ---------------------------------------------------------------------------------------------
// The persisted fold (doc_versions). Facts land in SQL; DAG judgment stays above, in Rust.
//
// `doc_versions.parents` codec: a canonical CBOR array of 32-byte byte strings - the same v0
// subset the proto crate speaks. MAX_PARENTS is 16, so the array header is always the single
// byte 0x80|len; each item is bstr(32) = 0x58 0x20 + the hash.

/// Refs as a column: plain concatenation of 16-byte ids. Never a protocol - this value is
/// read only by its own decoder below, exactly like `fragments.auth_path`'s packing.
fn encode_refs(refs: &[[u8; 16]]) -> Vec<u8> {
    refs.concat()
}

/// Truncation degrades to fewer refs, never a panic: the bytes come off disk.
fn decode_refs(bytes: &[u8]) -> Vec<[u8; 16]> {
    bytes.as_chunks::<16>().0.to_vec()
}

fn encode_parents(parents: &[[u8; 32]]) -> Vec<u8> {
    debug_assert!(parents.len() <= DocHeaderPlain::MAX_PARENTS);
    let mut out = Vec::with_capacity(1 + parents.len() * 34);
    out.push(0x80 | parents.len() as u8);
    for parent in parents {
        out.push(0x58);
        out.push(32);
        out.extend_from_slice(parent);
    }
    out
}

fn decode_parents(bytes: &[u8]) -> Result<Vec<[u8; 32]>, AppError> {
    let corrupt = || AppError::Internal(anyhow!("corrupt parents CBOR in doc_versions"));
    let (&head, mut rest) = bytes.split_first().ok_or_else(corrupt)?;
    if head & 0xE0 != 0x80 || head & 0x1F > 23 {
        return Err(corrupt());
    }
    let mut parents = Vec::with_capacity((head & 0x1F) as usize);
    for _ in 0..head & 0x1F {
        let (item, tail) = rest.split_at_checked(34).ok_or_else(corrupt)?;
        if item[0] != 0x58 || item[1] != 32 {
            return Err(corrupt());
        }
        parents.push(item[2..].try_into().expect("34-byte split holds 32 bytes"));
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(corrupt());
    }
    Ok(parents)
}

/// A content print as `doc_versions` keeps it: only on the private lane.
fn private_print(lane: &str, print: Option<[u8; 32]>) -> Option<Vec<u8>> {
    print.filter(|_| lane == "private").map(|p| p.to_vec())
}

/// Fold one decrypted header into `doc_versions`. A version is an immutable fact and its entry
/// hash is its identity, so the primary key dedups refolds - INSERT OR IGNORE, no LWW - which
/// is also what makes concurrent catch-ups benign.
async fn fold_header(
    db: &Db,
    signed: &SignedEntry,
    header: &DocHeaderPlain,
    lane: &str,
) -> Result<(), AppError> {
    db.execute(
        "INSERT OR IGNORE INTO doc_versions
           (entry_hash, doc_id, parents, title, body_hash, file_hash, format, width, height,
            duration_ms, thumb_hash, preview_hash, animation, part_of, refs, timestamp_ms, seq, author_pubkey, lane,
            reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled, trusted_only,
            onward, dated_ms, body_print, thumb_print, source_print)
         VALUES (:entry_hash, :doc_id, :parents, :title, :body_hash, :file_hash, :format,
                 :width, :height, :duration_ms, :thumb_hash, :preview_hash, :animation, :part_of, :refs,
                 :timestamp_ms, :seq, :author_pubkey, :lane,
                 :reply_to_root, :reply_to_doc, :thread_root_root, :thread_root_doc, :settled,
                 :trusted_only, :onward, :dated_ms, :body_print, :thumb_print, :source_print)",
        turso::named_params! {
            // Content prints are the private lane's alone (plans/DEDUP.md, ruling 2): a public
            // header's would be dropped here even if a writer ever made one.
            ":body_print": private_print(lane, header.prints.body),
            ":thumb_print": private_print(lane, header.prints.thumb),
            ":source_print": private_print(lane, header.prints.source),
            ":settled": i64::from(header.settled),
            ":trusted_only": i64::from(header.trusted_only),
            ":onward": i64::from(header.onward),
            ":dated_ms": header.dated_ms,
            ":reply_to_root": header.reply_to.map(|(r, _)| hex::encode(r)),
            ":reply_to_doc": header.reply_to.map(|(_, d)| hex::encode(d)),
            ":thread_root_root": header.thread_root.map(|(r, _)| hex::encode(r)),
            ":thread_root_doc": header.thread_root.map(|(_, d)| hex::encode(d)),
            ":entry_hash": signed.hash().as_slice(),
            ":doc_id": header.doc_id.as_slice(),
            ":parents": encode_parents(&header.parents),
            ":title": header.title.as_str(),
            ":body_hash": header.body_hash.as_slice(),
            ":file_hash": header.file_hash.as_slice(),
            ":format": header.format.map(|f| f as i64),
            ":width": header.width.map(i64::from),
            ":height": header.height.map(i64::from),
            ":duration_ms": header.duration_ms.map(|d| d as i64),
            ":thumb_hash": header.thumb_hash.map(|h| h.to_vec()),
            ":preview_hash": header.preview_hash.map(|h| h.to_vec()),
            ":animation": i64::from(header.animation),
            ":part_of": header.part_of.map(|p| p.to_vec()),
            ":refs": encode_refs(&header.refs),
            ":timestamp_ms": signed.entry().timestamp_ms,
            ":seq": signed.entry().seq as i64,
            ":author_pubkey": hex::encode(signed.entry().chain.author),
            ":lane": lane,
        },
    )
    .await
    .context("folding doc version")
    .map_err(AppError::Internal)?;
    Ok(())
}

/// Catch `doc_versions` up to the notes chains: fetch headers past each chain's watermark,
/// open + fold each, advance watermarks. Same catch-up-on-read discipline and stall rule as the
/// private store (record::private's module doc is the doctrine): a watermark never passes a
/// header this key-set cannot open, so later reads retry it; openable headers past a stall
/// still fold (idempotently) and stay visible. Returns how many fetched headers would not open,
/// which - because watermarks never pass one - equals the count across the whole stored log.
async fn catch_up(db: &Db, keys: &EpochKeys) -> Result<usize, AppError> {
    let entries = crate::record::imaol::entries_past_watermarks(
        db,
        service::DOCUMENTS_PRIVATE,
        entry_type::DOC_HEADER,
    )
    .await?;

    let mut by_author: BTreeMap<String, Vec<SignedEntry>> = BTreeMap::new();
    for signed in entries {
        by_author.entry(hex::encode(signed.entry().chain.author)).or_default().push(signed);
    }

    let mut undecryptable = 0usize;
    let mut changed: BTreeSet<[u8; 16]> = BTreeSet::new();
    // Each document's versions folded THIS pass, for the save fast-forward (`refresh_doc_heads`).
    let mut fresh: BTreeMap<[u8; 16], Vec<Version>> = BTreeMap::new();
    let mut advances: Vec<(String, u64)> = Vec::new();
    for (author_hex, chain) in by_author {
        let mut advance_to: Option<u64> = None;
        let mut stalled = false;
        for signed in chain {
            let seq = signed.entry().seq;
            let record = match &signed.entry().payload {
                Payload::Inline(payload) => match PrivateRecord::decode(payload) {
                    Ok(record) => Some(record),
                    Err(_) => {
                        tracing::warn!(seq, "skipping undecodable doc-header payload");
                        None
                    }
                },
                _ => None,
            };
            let opened = match record {
                Some(record) => open_doc_header(&record, keys),
                None => Opened::Garbage, // wrong shape from a buggy writer: never improves
            };
            match opened {
                Opened::Plain(header) => {
                    changed.insert(header.doc_id);
                    fold_header(db, &signed, &header, "private").await?;
                    fresh.entry(header.doc_id).or_default().push(Version {
                        hash: *signed.hash(),
                        header: header.clone(),
                        timestamp_ms: signed.entry().timestamp_ms,
                        author: signed.entry().chain.author,
                    });
                    if !stalled {
                        advance_to = Some(seq);
                    }
                }
                Opened::Garbage => {
                    if !stalled {
                        advance_to = Some(seq);
                    }
                }
                Opened::NoKey => {
                    undecryptable += 1;
                    if !stalled {
                        stalled = true;
                        tracing::warn!(
                            author = %author_hex,
                            seq,
                            "doc-header fold stalled: no key for this entry's epoch; \
                             will retry (adoption resealing may deliver it)"
                        );
                    }
                }
            }
        }
        if let Some(folded_seq) = advance_to {
            advances.push((author_hex, folded_seq));
        }
    }

    // The PUBLIC lane's sweep rides along (its own fn: the anonymous serving routes run it
    // without any epoch keys in hand).
    let public_changed = catch_up_public_lane(db).await?;
    changed.extend(public_changed);

    // Re-memoize doc_heads for exactly the documents whose inputs changed this pass, BEFORE the
    // watermarks advance: a crash between the two re-runs the fold (idempotent) and re-derives
    // the memo, so doc_heads can lag the log only transiently, never permanently.
    refresh_doc_heads(db, &changed, &fresh).await?;
    for (author_hex, folded_seq) in advances {
        crate::record::imaol::advance_watermark(
            db,
            &author_hex,
            service::DOCUMENTS_PRIVATE,
            folded_seq,
        )
        .await?;
    }
    Ok(undecryptable)
}

/// The public lane's half of the fold: service POSTS, headers plain on the wire (no epoch,
/// no stall state - an undecodable public header is garbage, never NoKey). One document
/// model, two lanes; crossing between them is a copy, never a flip. Keyless on purpose:
/// the anonymous /id serving routes catch up through this without touching the private
/// half, and it advances its own watermarks + memoizes its own changed heads.
pub(crate) async fn catch_up_public_lane(db: &Db) -> Result<BTreeSet<[u8; 16]>, AppError> {
    // **Both public entry types in ONE pass**, because a view watermark is per (author,
    // service) and two folds sharing a service would fight over one cursor - a retraction
    // folded by a pass that then advanced past headers, or the reverse, loses entries silently.
    // (This is the same constraint that put rebroadcasts on their own chain; here the two types
    // genuinely belong on one chain, so the fold is what has to widen.)
    let mut public_entries =
        crate::record::imaol::entries_past_watermarks(db, service::POSTS, entry_type::DOC_HEADER)
            .await?;
    public_entries.extend(
        crate::record::imaol::entries_past_watermarks(db, service::POSTS, entry_type::POST_RETRACT)
            .await?,
    );
    let mut by_author: BTreeMap<String, Vec<SignedEntry>> = BTreeMap::new();
    for signed in public_entries {
        by_author.entry(hex::encode(signed.entry().chain.author)).or_default().push(signed);
    }
    let mut changed: BTreeSet<[u8; 16]> = BTreeSet::new();
    let mut advances: Vec<(String, u64)> = Vec::new();
    for (author_hex, mut chain) in by_author {
        // Two type-filtered reads concatenated are not in seq order; the watermark and the LWW
        // comparisons both assume they are.
        chain.sort_by_key(|s| s.entry().seq);
        let mut advance_to: Option<u64> = None;
        for signed in chain {
            if let Payload::Inline(payload) = &signed.entry().payload {
                match signed.entry().entry_type {
                    entry_type::POST_RETRACT => {
                        match ringtome_proto::PostRetraction::decode(payload) {
                            Ok(tombstone) => {
                                changed.insert(tombstone.doc_id);
                                fold_retraction(db, &signed, &tombstone).await?;
                            }
                            Err(_) => tracing::warn!(
                                seq = signed.entry().seq,
                                "skipping undecodable post retraction"
                            ),
                        }
                    }
                    _ => match ringtome_proto::DocHeaderPlain::decode(payload) {
                        Ok(header) => {
                            changed.insert(header.doc_id);
                            fold_header(db, &signed, &header, "public").await?;
                        }
                        Err(_) => tracing::warn!(
                            seq = signed.entry().seq,
                            "skipping undecodable public doc header"
                        ),
                    },
                }
            }
            advance_to = Some(signed.entry().seq);
        }
        if let Some(folded_seq) = advance_to {
            advances.push((author_hex, folded_seq));
        }
    }
    refresh_doc_heads(db, &changed, &BTreeMap::new()).await?;
    for (author_hex, folded_seq) in advances {
        crate::record::imaol::advance_watermark(db, &author_hex, service::POSTS, folded_seq)
            .await?;
    }
    Ok(changed)
}

/// One public document's header entry, as its author signed it.
///
/// The exact bytes, never re-encoded: a fragment travels as the author's own signature over the
/// author's own bytes, and re-serializing would break the one property that makes a relay
/// harmless (`net::fragment`).
pub async fn public_header_entry(
    db: &Db,
    doc_id: &[u8; 16],
) -> Result<Option<SignedEntry>, AppError> {
    let Some(head) = public_head(db, doc_id).await? else {
        return Ok(None);
    };
    crate::record::imaol::entry_by_hash(db, &head.head).await
}

/// The `authorize` entries proving `entry`'s signer speaks for `root`, root first.
///
/// The same walk `outbox::auth_path` assembles for a delivered notice, from the same identity
/// chain - a fragment has to carry it for the same reason an envelope does: the recipient has
/// no copy of this author's key tree and must verify from the bytes in hand.
pub async fn auth_path_for(
    db: &Db,
    root_hex: &str,
    entry: &SignedEntry,
) -> Result<Vec<Vec<u8>>, AppError> {
    let Some(root) = crate::pubkey::decode(root_hex) else {
        return Ok(Vec::new());
    };
    crate::outbox::auth_path_from(db, &root, &entry.entry().chain.author)
        .await
        .map_err(AppError::Internal)
}

/// The proof behind a `Gone`: this author's signed `post-retract` for one document, with the
/// delegation path a stranger needs to verify it (net::fragment serves it; the asker checks it
/// with `verify_retraction`, offline, exactly as a fragment is checked).
///
/// `None` when no retraction entry exists - and the callers turn that into `Unknown`, never a
/// bare `Gone`, which is a correctness rule and not a shrug: a document can be off the shelf
/// without being retracted (the equivocation quarantine presents an empty shelf), and before
/// proofs, that case answered `Gone` to every fragment asker - a quarantine reading as a
/// deletion, permanently, to everyone downstream. What cannot be proven is not asserted.
pub async fn retraction_proof(
    db: &Db,
    author_hex: &str,
    doc_id: &[u8; 16],
) -> Result<Option<(Vec<u8>, Vec<Vec<u8>>)>, AppError> {
    let row: Option<(Vec<u8>,)> = db
        .fetch_optional(
            "SELECT entry_hash FROM public_retractions WHERE doc_id = ?1",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading a retraction's identity")
        .map_err(AppError::Internal)?;
    let Some((hash_bytes,)) = row else {
        return Ok(None);
    };
    let hash = hash32(&hash_bytes)?;
    let Some(entry) = crate::record::imaol::entry_by_hash(db, &hash).await? else {
        // The fold knows a hash the chain no longer holds - a repudiation's genesis cut can do
        // this. Unprovable is unsayable, same rule as above.
        return Ok(None);
    };
    let auth_path = auth_path_for(db, author_hex, &entry).await?;
    Ok(Some((entry.bytes().to_vec(), auth_path)))
}

/// Withdraw one public document: append the tombstone to the persona's POSTS chain.
///
/// Public, unlike `Documents::delete`, which writes an epoch-encrypted set-add on the doc-meta
/// chain and therefore reaches only the author's own devices. Both exist and mean different
/// things: the private one hides a document from its author's own lists, the public one tells
/// the network it is gone. Publishing something and then deleting it needs both, which is why
/// the route below writes both.
pub async fn retract_public(
    db: &Db,
    key: &ringtome_proto::SigningKey,
    doc_id: &[u8; 16],
) -> Result<SignedEntry, AppError> {
    let payload = ringtome_proto::PostRetraction { doc_id: *doc_id }.encode();
    crate::record::imaol::append(
        db,
        key,
        service::POSTS,
        entry_type::POST_RETRACT,
        Payload::Inline(payload),
    )
    .await
}

/// The implicit tags (Curtis, 2026-10-01): "image", "video" and "audio", on whatever holds that
/// kind of media - a picture is an image, a note embedding one is too, a post publishing one says
/// so in public - and one length tag on whatever is words ([`length_tag`]). Never written to the
/// private chain: a private document's are worked out each time its list row is built (the
/// built-in pictures' folder tags are the precedent), so they come and go with what the document
/// holds, on their own. Publish states them as ordinary tags, because a reader on another node
/// knows nothing of how they were derived and needs none of it - and a republish that no longer
/// earns one retracts it like any tag the draft stopped carrying. In this order wherever listed.
pub const IMPLICIT_TAGS: [&str; 7] =
    ["image", "video", "audio", "micro", "short", "medium", "long"];

/// How many words a body holds: whitespace-separated runs with a letter or digit in them, so
/// punctuation alone isn't a word and a link counts as one.
pub fn word_count(body: &str) -> i64 {
    body.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count() as i64
}

/// The length tag for so many words: under 75 micro, to 500 short, to 2,000 medium, and long
/// past that (Curtis, 2026-10-01). Nothing at all for no words - an empty note is no length.
pub fn length_tag(words: i64) -> Option<&'static str> {
    match words {
        ..=0 => None,
        1..75 => Some("micro"),
        75..500 => Some("short"),
        500..2000 => Some("medium"),
        _ => Some("long"),
    }
}

/// The implicit tag a document of this format carries itself, if any. A silent loop is a
/// moving picture, so it is an image, however it is stored.
pub fn media_tag(format: Option<u64>, animation: bool) -> Option<&'static str> {
    match Format::from_wire(format) {
        Format::Avif | Format::Apng => Some("image"),
        Format::WebmAv1 if animation => Some("image"),
        Format::WebmAv1 => Some("video"),
        Format::OggOpus => Some("audio"),
        _ => None,
    }
}

/// The implicit tags of a post naming documents of these formats - `(format, animation)` each -
/// for a post whose twins aren't public ones (a group post's media, roster.rs).
pub fn implicit_tags_of(named: impl Iterator<Item = (Option<u64>, bool)>) -> Vec<&'static str> {
    implicit_of(&[], named.map(|(format, animation)| media_tag(format, animation)))
}

/// A document's own tags joined with the kinds of what it names, in [`IMPLICIT_TAGS`] order.
fn implicit_of(
    own: &[Option<&'static str>],
    named: impl Iterator<Item = Option<&'static str>>,
) -> Vec<&'static str> {
    let have: HashSet<&'static str> =
        own.iter().copied().flatten().chain(named.flatten()).collect();
    IMPLICIT_TAGS.into_iter().filter(|t| have.contains(t)).collect()
}

/// What a private document holds, as its list row says it: its implicit tags, and how many words
/// it is when it is words (`None` for a drawing or a medium, which have none to count) - the bulk
/// panel sums them for a selection (Curtis, 2026-10-23).
#[derive(Clone, Default)]
pub struct Implicit {
    pub tags: Vec<&'static str>,
    pub words: Option<i64>,
}

/// Every private document's implicit tags and word count, off the memoized heads, each head's
/// `refs`, and the search rows' word counts - three reads, no body opened. The counts are as fresh
/// as the search index's last refresh ([`search_rows`]; the stream refreshes it before it builds
/// the list). `gone` are documents to count as absent (the deleted). Only documents that have
/// either appear.
pub async fn private_implicit_tags(
    db: &Db,
    keys: &EpochKeys,
    gone: &HashSet<[u8; 16]>,
) -> Result<BTreeMap<[u8; 16], Implicit>, AppError> {
    catch_up(db, keys).await?;
    // The three reads kept against their tables (plans/CACHE.md, Stage 8): every list and tree
    // read and the stream's gather made them, the join ~280 ms a time on the live server. The
    // deleted (`gone`) are applied after, being the caller's.
    static KEPT: crate::db::KeptByWrites<std::sync::Arc<ImplicitReads>> =
        crate::db::KeptByWrites::new(&["doc_heads", "doc_versions", "doc_search"]);
    let stamp = KEPT.stamp(db);
    let reads = match KEPT.get(db, stamp) {
        Some(reads) => reads,
        None => {
            let reads = std::sync::Arc::new(implicit_reads(db).await?);
            KEPT.keep(db, stamp, reads.clone());
            reads
        }
    };
    let (heads, refs, words) = (&reads.0, &reads.1, &reads.2);
    let kind: BTreeMap<[u8; 16], Option<&'static str>> = heads
        .iter()
        .filter_map(|(id, format, animation)| {
            let id = <[u8; 16]>::try_from(id.as_slice()).ok()?;
            (!gone.contains(&id))
                .then(|| (id, media_tag(format.map(|f| f as u64), *animation != 0)))
        })
        .collect();
    Ok(kind
        .iter()
        .map(|(id, own)| {
            let named = refs.get(id).into_iter().flatten().map(|r| kind.get(r).copied().flatten());
            let count = words.get(id.as_slice()).copied();
            let length = count.and_then(length_tag);
            (*id, Implicit { tags: implicit_of(&[*own, length], named), words: count })
        })
        .filter(|(_, held)| !held.tags.is_empty() || held.words.is_some())
        .collect())
}

/// The private documents whose display head embeds `doc_id` (header `refs`) - a picture dragged
/// into a note: who to ask when its title changes (store `relabel_links`).
pub async fn embedders(db: &Db, doc_id: &[u8; 16]) -> Result<Vec<[u8; 16]>, AppError> {
    let rows: Vec<(Vec<u8>, Vec<u8>)> = db
        .fetch_all(
            "SELECT h.doc_id, v.refs FROM doc_heads h
             JOIN doc_versions v ON v.entry_hash = h.entry_hash AND v.doc_id = h.doc_id
             WHERE h.lane = 'private' AND length(v.refs) > 0",
            (),
        )
        .await
        .context("reading private refs for a retitle")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter(|(_, refs)| decode_refs(refs).contains(doc_id))
        .filter_map(|(id, _)| <[u8; 16]>::try_from(id.as_slice()).ok())
        .collect())
}

/// `private_implicit_tags`' three reads: the private heads' formats, their refs, the word counts.
type ImplicitReads =
    (Vec<(Vec<u8>, Option<i64>, i64)>, BTreeMap<[u8; 16], Vec<[u8; 16]>>, BTreeMap<Vec<u8>, i64>);

async fn implicit_reads(db: &Db) -> Result<ImplicitReads, AppError> {
    let heads: Vec<(Vec<u8>, Option<i64>, i64)> = db
        .fetch_all("SELECT doc_id, format, animation FROM doc_heads WHERE lane = 'private'", ())
        .await
        .context("reading private formats for implicit tags")
        .map_err(AppError::Internal)?;
    let refs: Vec<(Vec<u8>, Vec<u8>)> = db
        .fetch_all(
            "SELECT h.doc_id, v.refs FROM doc_heads h
             JOIN doc_versions v ON v.entry_hash = h.entry_hash AND v.doc_id = h.doc_id
             WHERE h.lane = 'private' AND length(v.refs) > 0",
            (),
        )
        .await
        .context("reading private refs for implicit tags")
        .map_err(AppError::Internal)?;
    let refs: BTreeMap<[u8; 16], Vec<[u8; 16]>> = refs
        .into_iter()
        .filter_map(|(id, r)| Some((<[u8; 16]>::try_from(id.as_slice()).ok()?, decode_refs(&r))))
        .collect();
    let words: BTreeMap<Vec<u8>, i64> = db
        .fetch_all::<(Vec<u8>, i64)>(
            "SELECT doc_id, words FROM doc_search WHERE words IS NOT NULL",
            (),
        )
        .await
        .context("reading word counts for implicit tags")
        .map_err(AppError::Internal)?
        .into_iter()
        .collect();
    Ok((heads, refs, words))
}

/// The book a public post is a page of (header key 19), off its signed header; `None` for a
/// post that is no book's page, or one this node does not hold.
pub async fn public_part_of(db: &Db, post_id: &[u8; 16]) -> Result<Option<[u8; 16]>, AppError> {
    let Some(entry) = public_header_entry(db, post_id).await? else {
        return Ok(None);
    };
    let Payload::Inline(payload) = &entry.entry().payload else {
        return Ok(None);
    };
    Ok(DocHeaderPlain::decode(payload).ok().and_then(|h| h.part_of))
}

/// A public post's implicit tags: what its header's refs - the pictures, films and sounds it
/// publishes, as public twins - are. Read off the post as minted, so it says what the post
/// carries, foreign pictures copied in included.
pub async fn public_implicit_tags(
    db: &Db,
    post_id: &[u8; 16],
) -> Result<Vec<&'static str>, AppError> {
    let Some(entry) = public_header_entry(db, post_id).await? else {
        return Ok(Vec::new());
    };
    let Payload::Inline(payload) = &entry.entry().payload else {
        return Ok(Vec::new());
    };
    let Ok(header) = DocHeaderPlain::decode(payload) else {
        return Ok(Vec::new());
    };
    let mut named = Vec::new();
    for r in &header.refs {
        let row: Option<(Option<i64>, i64)> = db
            .fetch_optional(
                "SELECT format, animation FROM doc_heads WHERE doc_id = ?1 AND lane = 'public'",
                (r.to_vec(),),
            )
            .await
            .context("reading a twin's format for implicit tags")
            .map_err(AppError::Internal)?;
        named.push(
            row.and_then(|(format, animation)| media_tag(format.map(|f| f as u64), animation != 0)),
        );
    }
    Ok(implicit_of(&[], named.into_iter()))
}

/// Whether every picture a public post names still stands - `false` when any of its header's refs
/// has been retracted. A book's rollout republishes such a page even though its words are
/// unchanged (Curtis, 2026-09-29): its pictures were retracted out from under it, and republishing
/// is what mints them fresh.
pub async fn refs_stand(db: &Db, post_id: &[u8; 16]) -> Result<bool, AppError> {
    let Some(entry) = public_header_entry(db, post_id).await? else {
        return Ok(true);
    };
    let Payload::Inline(payload) = &entry.entry().payload else {
        return Ok(true);
    };
    let Ok(header) = DocHeaderPlain::decode(payload) else {
        return Ok(true);
    };
    for r in &header.refs {
        if public_head(db, r).await?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The twins a post's retraction orphans: its public header's refs, less any that another
/// standing public post of this persona still names. A private twin is minted per bake and
/// belongs to one post; an external bake is shared per target URL between an author's posts
/// (`bake::ensure_bake`), so a takedown must not pull a picture out from under a post that
/// stands. Found 2026-09-05 by the combinations suite: a takedown buried the words and left
/// the sealed picture served at its own URL, key memo and all. Read BEFORE the post's own
/// tombstone lands - a retracted post has no public head to read refs from.
pub async fn orphaned_twins(db: &Db, post_id: &[u8; 16]) -> Result<Vec<[u8; 16]>, AppError> {
    let Some(entry) = public_header_entry(db, post_id).await? else {
        return Ok(Vec::new());
    };
    let Payload::Inline(payload) = &entry.entry().payload else {
        return Ok(Vec::new());
    };
    let Ok(header) = DocHeaderPlain::decode(payload) else {
        return Ok(Vec::new());
    };
    if header.refs.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(Vec<u8>, Vec<u8>)> = db
        .fetch_all(
            "SELECT h.doc_id, v.refs FROM doc_heads h
             JOIN doc_versions v ON v.entry_hash = h.entry_hash AND v.doc_id = h.doc_id
             WHERE h.lane = 'public' AND length(v.refs) > 0
               AND h.doc_id NOT IN (SELECT doc_id FROM public_retractions)",
            (),
        )
        .await
        .context("reading public refs for a retraction")
        .map_err(AppError::Internal)?;
    let mut still_named = std::collections::HashSet::new();
    for (id, refs) in rows {
        if id.as_slice() == post_id {
            continue;
        }
        still_named.extend(decode_refs(&refs));
    }
    Ok(header.refs.into_iter().filter(|r| !still_named.contains(r)).collect())
}

/// Every public document a standing post of this persona names among its refs, `except` one
/// post's own: what a caller with its own candidates weighs a takedown against (a mixtape's
/// dropped tracks, bake.rs). The excepted post is the one just re-published, whose head row may
/// not have caught up with the version that dropped them - the caller knows what it names now.
pub async fn standing_refs(
    db: &Db,
    except: &[u8; 16],
) -> Result<std::collections::HashSet<[u8; 16]>, AppError> {
    let rows: Vec<(Vec<u8>, Vec<u8>)> = db
        .fetch_all(
            "SELECT h.doc_id, v.refs FROM doc_heads h
             JOIN doc_versions v ON v.entry_hash = h.entry_hash AND v.doc_id = h.doc_id
             WHERE h.lane = 'public' AND length(v.refs) > 0
               AND h.doc_id NOT IN (SELECT doc_id FROM public_retractions)",
            (),
        )
        .await
        .context("reading the refs standing posts name")
        .map_err(AppError::Internal)?;
    let mut named = std::collections::HashSet::new();
    for (id, refs) in rows {
        if id.as_slice() != except {
            named.extend(decode_refs(&refs));
        }
    }
    Ok(named)
}

/// The refs a standing public post's head names, or none.
pub async fn public_refs(db: &Db, post_id: &[u8; 16]) -> Result<Vec<[u8; 16]>, AppError> {
    let Some(entry) = public_header_entry(db, post_id).await? else {
        return Ok(Vec::new());
    };
    let Payload::Inline(payload) = &entry.entry().payload else {
        return Ok(Vec::new());
    };
    Ok(DocHeaderPlain::decode(payload).map(|h| h.refs).unwrap_or_default())
}

/// Fold one `post-retract` tombstone: the document is withdrawn.
///
/// The LWW stamp below settles retractions against OTHER RETRACTIONS - re-retracting is
/// idempotent (see the route), and two of this author's computers doing it at once must land on
/// one row rather than flapping. It does not weigh a retraction against a publication, and there
/// is no rule here that could: **withdrawal is final for the document id**, which
/// `retracted_doc_ids` states and the whole share tree relies on.
///
/// Said plainly because the comment this replaces claimed the opposite - that a retraction
/// "does not win by arriving late" against "a later re-publication", and cited a `retracted_after`
/// that has never existed in this tree. Prose describing a function nobody wrote outranked the
/// code for as long as anyone was reading instead of grepping (2026-08-13, after it was quoted
/// back as canon in an argument for a protocol change the model did not need).
async fn fold_retraction(
    db: &Db,
    signed: &SignedEntry,
    tombstone: &ringtome_proto::PostRetraction,
) -> Result<(), AppError> {
    db.execute(
        "INSERT INTO public_retractions
           (doc_id, timestamp_ms, seq, entry_hash, received_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(doc_id) DO UPDATE SET
           timestamp_ms = excluded.timestamp_ms,
           seq = excluded.seq,
           entry_hash = excluded.entry_hash,
           received_at_ms = excluded.received_at_ms
         WHERE (excluded.timestamp_ms, excluded.seq, excluded.entry_hash)
             > (public_retractions.timestamp_ms, public_retractions.seq,
                public_retractions.entry_hash)",
        (
            tombstone.doc_id.as_slice(),
            signed.entry().timestamp_ms,
            signed.entry().seq as i64,
            signed.hash().as_slice(),
            crate::clock::now_ms(),
        ),
    )
    .await
    .context("folding a post retraction")
    .map_err(AppError::Internal)?;
    Ok(())
}

/// Re-resolve and upsert one `doc_heads` row per changed document. NOT judgment-in-SQL: every
/// value written here is the output of the same Rust resolver every keyed read runs
/// (`Doc::thread` + `display_head`) - this is that resolution *memoized*, recomputed only for
/// documents whose `doc_versions` inputs changed, and disposable like every view.
async fn refresh_doc_heads(
    db: &Db,
    changed: &BTreeSet<[u8; 16]>,
    fresh: &BTreeMap<[u8; 16], Vec<Version>>,
) -> Result<(), AppError> {
    let rewritten = rewrite_doc_heads(db, changed, fresh).await;
    // The kept body tags of exactly these documents (crate::revalidate) - after the rows are
    // written, and whether or not every one was: a failure partway may have written some.
    crate::revalidate::changed(db.root(), changed);
    rewritten
}

async fn rewrite_doc_heads(
    db: &Db,
    changed: &BTreeSet<[u8; 16]>,
    fresh: &BTreeMap<[u8; 16], Vec<Version>>,
) -> Result<(), AppError> {
    for doc_id in changed {
        // The save fast-forward (2026-10-03): one new version, on exactly the document's true
        // heads, while it showed one logical head - an ordinary save. The new version is then
        // the only head, true and logical, and the display head; nothing else about the row
        // moves but what the version carries and its genesis, which stays. So the row is
        // written from the version alone, never rebuilt from the whole history - which made an
        // often-saved note save slower the longer it lived. Anything else - a merge, a twin, a
        // fork, a memo without its true heads, a public post - is rebuilt the whole way.
        if let Some(genesis_ms) = fast_forward(db, doc_id, fresh.get(doc_id)).await? {
            #[cfg(test)]
            FAST_FORWARDS.with(|n| n.set(n.get() + 1));
            let version = fresh[doc_id][0].clone();
            let hash = version.hash;
            let mut doc = Doc {
                lane: "private".to_string(),
                heads: vec![hash],
                logical_heads: vec![hash],
                ..Doc::default()
            };
            doc.versions.insert(hash, version);
            memoize_doc(db, doc_id, &doc, Some(genesis_ms)).await?;
            continue;
        }
        let doc = load_doc(db, doc_id).await?;
        memoize_doc(db, doc_id, &doc, None).await?;
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// How many memo rows the save fast-forward wrote on this thread - a test's proof that the
    /// row it compared came from the fast path, not the whole way.
    static FAST_FORWARDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Whether this pass's change to a document is an ordinary save on its only head - one new
/// version whose parents are exactly the memo's true heads, the memo showing one logical head -
/// and if so the genesis the memo holds, which a save never moves.
async fn fast_forward(
    db: &Db,
    doc_id: &[u8; 16],
    fresh: Option<&Vec<Version>>,
) -> Result<Option<i64>, AppError> {
    let Some([version]) = fresh.map(Vec::as_slice) else { return Ok(None) };
    /// The memo's lane, logical-head count, true heads and genesis.
    type Memo = (String, i64, Option<Vec<u8>>, i64);
    let memo: Option<Memo> = db
        .fetch_optional(
            "SELECT lane, logical_heads, true_heads, genesis_ms FROM doc_heads WHERE doc_id = ?1",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading a document's head memo")
        .map_err(AppError::Internal)?;
    let Some((lane, logical, Some(true_heads), genesis_ms)) = memo else { return Ok(None) };
    if lane != "private" || logical != 1 || true_heads.is_empty() || true_heads.len() % 32 != 0 {
        return Ok(None);
    }
    let was: BTreeSet<[u8; 32]> =
        true_heads.chunks(32).filter_map(|c| <[u8; 32]>::try_from(c).ok()).collect();
    let on: BTreeSet<[u8; 32]> = version.header.parents.iter().copied().collect();
    Ok((was == on).then_some(genesis_ms))
}

/// Write one document's `doc_heads` row from its threaded `Doc` - the whole document, or (the
/// save fast-forward) its one new head with `genesis_ms` carried over from the memo.
async fn memoize_doc(
    db: &Db,
    doc_id: &[u8; 16],
    doc: &Doc,
    genesis: Option<i64>,
) -> Result<(), AppError> {
    {
        // No display head (nothing decrypted for this doc yet): nothing to memoize.
        let Some(head) = doc.display_head() else {
            return Ok(());
        };
        // The claimed stamp of the document's genesis: its parentless version(s) - earliest
        // wins if retention/criss-cross left several - falling back to the earliest version we
        // hold when the true genesis is outside retention.
        let earliest =
            doc.versions.values().map(|v| v.timestamp_ms).min().unwrap_or(head.timestamp_ms);
        let genesis_ms = genesis.unwrap_or_else(|| {
            doc.versions
                .values()
                .filter(|v| v.header.parents.is_empty())
                .map(|v| v.timestamp_ms)
                .min()
                .unwrap_or(earliest)
        });
        // The logical-head SET, as one comparable value plus its bodies' hashes - the search
        // index's staleness inputs, computed here where the set is already in hand. Sorted:
        // the set has no inherent order and the fingerprint must not invent one.
        let mut sorted_heads = doc.logical_heads.clone();
        sorted_heads.sort();
        let mut heads_hasher = blake3::Hasher::new();
        let mut head_bodies: Vec<[u8; 32]> = Vec::new();
        for h in &sorted_heads {
            heads_hasher.update(h);
            if let Some(v) = doc.versions.get(h) {
                head_bodies.push(v.header.file_hash);
            }
        }
        head_bodies.sort();
        let head_bodies: Vec<u8> = head_bodies.into_iter().flatten().collect();
        // The TRUE heads beside the logical count (0030): what a save must parent on, so the
        // editor's load can learn them without rebuilding the history.
        let mut true_heads = doc.heads.clone();
        true_heads.sort();
        let true_heads: Vec<u8> = true_heads.into_iter().flatten().collect();
        db.execute(
            "INSERT INTO doc_heads
               (doc_id, lane, entry_hash, title, format, file_hash, width, height, duration_ms,
                thumb_hash, preview_hash, animation, part_of, logical_heads, diverged, genesis_ms, head_ms,
                heads_fp, head_bodies, true_heads,
                reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled,
                trusted_only, onward, dated_ms)
             VALUES (:doc_id, :lane, :entry_hash, :title, :format, :file_hash, :width, :height,
                     :duration_ms, :thumb_hash, :preview_hash, :animation, :part_of, :logical_heads, :diverged,
                     :genesis_ms, :head_ms, :heads_fp, :head_bodies, :true_heads,
                     :reply_to_root, :reply_to_doc, :thread_root_root, :thread_root_doc, :settled,
                     :trusted_only, :onward, :dated_ms)
             ON CONFLICT(doc_id) DO UPDATE SET
               lane = excluded.lane,
               entry_hash = excluded.entry_hash,
               title = excluded.title,
               format = excluded.format,
               file_hash = excluded.file_hash,
               width = excluded.width,
               height = excluded.height,
               duration_ms = excluded.duration_ms,
               thumb_hash = excluded.thumb_hash,
               preview_hash = excluded.preview_hash,
               animation = excluded.animation,
               part_of = excluded.part_of,
               logical_heads = excluded.logical_heads,
               diverged = excluded.diverged,
               genesis_ms = excluded.genesis_ms,
               head_ms = excluded.head_ms,
               heads_fp = excluded.heads_fp,
               head_bodies = excluded.head_bodies,
               true_heads = excluded.true_heads,
               reply_to_root = excluded.reply_to_root,
               reply_to_doc = excluded.reply_to_doc,
               thread_root_root = excluded.thread_root_root,
               thread_root_doc = excluded.thread_root_doc,
               settled = excluded.settled,
               trusted_only = excluded.trusted_only,
               onward = excluded.onward,
               dated_ms = excluded.dated_ms",
            turso::named_params! {
                ":heads_fp": heads_hasher.finalize().as_bytes().to_vec(),
                ":head_bodies": head_bodies,
                ":true_heads": true_heads,
                ":reply_to_root": head.header.reply_to.map(|(r, _)| hex::encode(r)),
                ":reply_to_doc": head.header.reply_to.map(|(_, d)| hex::encode(d)),
                ":thread_root_root": head.header.thread_root.map(|(r, _)| hex::encode(r)),
                ":thread_root_doc": head.header.thread_root.map(|(_, d)| hex::encode(d)),
                ":settled": i64::from(head.header.settled),
                ":trusted_only": i64::from(head.header.trusted_only),
                ":onward": i64::from(head.header.onward),
                ":dated_ms": head.header.dated_ms,
                ":doc_id": doc_id.as_slice(),
                ":lane": doc.lane.as_str(),
                ":entry_hash": head.hash.as_slice(),
                ":title": head.header.title.as_str(),
                ":format": head.header.format.map(|f| f as i64),
                ":file_hash": head.header.file_hash.as_slice(),
                ":width": head.header.width.map(i64::from),
                ":height": head.header.height.map(i64::from),
                ":duration_ms": head.header.duration_ms.map(|d| d as i64),
                ":thumb_hash": head.header.thumb_hash.map(|h| h.to_vec()),
                ":preview_hash": head.header.preview_hash.map(|h| h.to_vec()),
                ":animation": i64::from(head.header.animation),
                ":part_of": head.header.part_of.map(|p| p.to_vec()),
                ":logical_heads": doc.logical_heads.len() as i64,
                ":diverged": i64::from(doc.diverged()),
                ":genesis_ms": genesis_ms,
                ":head_ms": head.timestamp_ms,
            },
        )
        .await
        .context("memoizing doc head")
        .map_err(AppError::Internal)?;
    }
    Ok(())
}

/// The drop half of rebuild (`imaol::rebuild_views`): wipe the persisted document view - the
/// folded facts AND the memoized resolutions. The next keyed materialize refolds both from the
/// log (a refold re-derives every doc's `doc_heads` row, since every doc changes in that pass).
pub(crate) async fn clear_view(db: &Db) -> Result<(), AppError> {
    let mut cleared = Ok(());
    for sql in ["DELETE FROM doc_versions", "DELETE FROM doc_heads", "DELETE FROM doc_search"] {
        if let Err(e) = db.execute(sql, ()).await {
            cleared = Err(AppError::Internal(e.context("clearing document views")));
            break;
        }
    }
    // Every kept body tag of the persona's goes with the view (crate::revalidate).
    crate::revalidate::cleared(db.root());
    cleared
}

/// A 16-byte id off a memo column (a document id, e.g. `part_of`).
fn hash16(b: &[u8]) -> Result<[u8; 16], AppError> {
    <[u8; 16]>::try_from(b)
        .map_err(|_| AppError::Internal(anyhow!("a memo column holds an id of the wrong width")))
}

fn hash32(bytes: &[u8]) -> Result<[u8; 32], AppError> {
    bytes
        .try_into()
        .map_err(|_| AppError::Internal(anyhow!("corrupt 32-byte column in doc_versions")))
}

/// Row shape of the doc_versions read, in SELECT order.
type VersionRow = (
    Vec<u8>,         // entry_hash
    Vec<u8>,         // doc_id
    Vec<u8>,         // parents (CBOR)
    String,          // title
    Vec<u8>,         // body_hash
    Vec<u8>,         // file_hash
    Option<i64>,     // format
    Option<i64>,     // width
    Option<i64>,     // height
    Option<i64>,     // duration_ms
    Option<Vec<u8>>, // thumb_hash
    Option<Vec<u8>>, // preview_hash
    i64,             // animation (header key 18)
    Option<Vec<u8>>, // part_of (header key 19)
    Vec<u8>,         // refs (concatenated 16-byte doc ids; empty = none)
    i64,             // timestamp_ms
    i64,             // seq (folded fact; the DAG doesn't use it)
    String,          // author_pubkey
    Option<String>,  // reply_to_root (hex; the thread links, PROJECT_PLAN's Replies slice 1)
    Option<String>,  // reply_to_doc
    Option<String>,  // thread_root_root
    Option<String>,  // thread_root_doc
    i64, // settled (PROJECT_PLAN's Post visibility: the author's no-shares-no-replies wish)
    i64, // trusted_only (PROJECT_PLAN's Post visibility slice 2)
    i64, // onward (header key 22; Contact tags, ruling 7)
    Option<i64>, // dated_ms (PUBLISH.md)
);

/// Rehydrate one stored version from its `doc_versions` row.
fn version_from_row(row: VersionRow) -> Result<([u8; 16], Version), AppError> {
    let (
        entry_hash,
        doc_id,
        parents,
        title,
        body_hash,
        file_hash,
        format,
        width,
        height,
        duration_ms,
        thumb_hash,
        preview_hash,
        animation,
        part_of,
        refs,
        timestamp_ms,
        _seq,
        author_hex,
        reply_to_root,
        reply_to_doc,
        thread_root_root,
        thread_root_doc,
        settled,
        trusted_only,
        onward,
        dated_ms,
    ) = row;
    let link = |root: Option<String>, doc: Option<String>| -> Option<([u8; 32], [u8; 16])> {
        let root = crate::pubkey::decode(&root?)?;
        let doc = hex::decode(doc?).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())?;
        Some((root, doc))
    };
    let reply_to = link(reply_to_root, reply_to_doc);
    let thread_root = link(thread_root_root, thread_root_doc);
    let hash = hash32(&entry_hash)?;
    let doc_id: [u8; 16] = doc_id
        .try_into()
        .map_err(|_| AppError::Internal(anyhow!("corrupt doc_id in doc_versions")))?;
    let author = hash32(&hex::decode(&author_hex).unwrap_or_default())?;
    let header = DocHeaderPlain {
        im: false,
        trusted_only: trusted_only != 0,
        onward: onward != 0,
        dated_ms,
        animation: animation != 0,
        part_of: part_of.as_deref().map(hash16).transpose()?,
        doc_id,
        parents: decode_parents(&parents)?,
        file_hash: hash32(&file_hash)?,
        body_hash: hash32(&body_hash)?,
        title,
        format: format.map(|f| f as u64),
        width: width.map(|w| w as u32),
        height: height.map(|h| h as u32),
        duration_ms: duration_ms.map(|d| d as u64),
        thumb_hash: thumb_hash.as_deref().map(hash32).transpose()?,
        preview_hash: preview_hash.as_deref().map(hash32).transpose()?,
        refs: decode_refs(&refs),
        // Not persisted in doc_versions, deliberately: on a chain-holding node the resolver
        // derives genesis from the parentless versions (the chain's own truth) and must never
        // consult a header CLAIM it can compute - the rug-forger's field is ignored here.
        genesis_ms: None,
        reply_to,
        thread_root,
        settled: settled != 0,
        sealed_title: None,
        seal_of: None,
        // Not rehydrated: the resolver and readers never ask, and the one writer that copies a
        // version's prints forward (a retitle) reads them off the row (`head_prints`).
        prints: Default::default(),
    };
    Ok((doc_id, Version { hash, header, timestamp_ms, author }))
}

/// The document as an editor opens it, WITHOUT its history (2026-10-03), when the memo can vouch
/// for it: one logical head, its true heads memoized (0030). The `Doc` holds only that head's
/// version, with the true heads beside it - every answer an editor's load asks of a whole `Doc`
/// (the display head, divergence, what a save must parent on, the resolved words) comes out the
/// same, because a document with one logical head resolves from that head alone. `None` sends
/// the caller the whole way (`materialize_one`): a diverged document, one whose true heads
/// aren't memoized yet, or nothing held.
pub async fn materialize_current(
    db: &Db,
    keys: &EpochKeys,
    doc_id: &[u8; 16],
) -> Result<Option<Doc>, AppError> {
    catch_up(db, keys).await?;
    /// The memo's display head, lane, logical-head count and true heads.
    type HeadMemo = (Vec<u8>, String, i64, Option<Vec<u8>>);
    let memo: Option<HeadMemo> = db
        .fetch_optional(
            "SELECT entry_hash, lane, logical_heads, true_heads FROM doc_heads WHERE doc_id = ?1",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading a document's head memo")
        .map_err(AppError::Internal)?;
    let Some((head, lane, logical, Some(true_heads))) = memo else {
        return Ok(None);
    };
    if logical != 1 || true_heads.is_empty() || true_heads.len() % 32 != 0 {
        return Ok(None);
    }
    let row: Option<VersionRow> = db
        .fetch_optional(
            "SELECT entry_hash, doc_id, parents, title, body_hash, file_hash, format, width,
                    height, duration_ms, thumb_hash, preview_hash, animation, part_of, refs, timestamp_ms, seq,
                    author_pubkey,
                    reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled, trusted_only, onward, dated_ms, part_of
             FROM doc_versions WHERE entry_hash = ?1 AND doc_id = ?2",
            (head, doc_id.to_vec()),
        )
        .await
        .context("reading a document's display head")
        .map_err(AppError::Internal)?;
    let Some(row) = row else { return Ok(None) };
    let (_, version) = version_from_row(row)?;
    let heads: Vec<[u8; 32]> =
        true_heads.chunks(32).filter_map(|c| <[u8; 32]>::try_from(c).ok()).collect();
    let mut doc = Doc { lane, heads, logical_heads: vec![version.hash], ..Doc::default() };
    doc.versions.insert(version.hash, version);
    Ok(Some(doc))
}

/// Load ONE document's DAG from the persisted fold and thread it - the memoizer's input,
/// identical to `materialize`'s slice for that doc (same rows, same resolver).
async fn load_doc(db: &Db, doc_id: &[u8; 16]) -> Result<Doc, AppError> {
    let rows: Vec<VersionRow> = db
        .fetch_all(
            "SELECT entry_hash, doc_id, parents, title, body_hash, file_hash, format, width,
                    height, duration_ms, thumb_hash, preview_hash, animation, part_of, refs, timestamp_ms, seq,
                    author_pubkey,
                    reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled, trusted_only, onward, dated_ms, part_of
             FROM doc_versions WHERE doc_id = ?1",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading one document's versions")
        .map_err(AppError::Internal)?;
    let mut doc = Doc::default();
    for row in rows {
        let (_, version) = version_from_row(row)?;
        doc.versions.insert(version.hash, version);
    }
    // The lane, read with the versions (the threading needs none of it since posts edit forever,
    // 2026-10-02; it once decided which public versions existed to thread).
    if let Some((lane,)) = db
        .fetch_optional::<(String,)>(
            "SELECT lane FROM doc_versions WHERE doc_id = ?1 LIMIT 1",
            (doc_id.to_vec(),),
        )
        .await
        .context("reading one document's lane")
        .map_err(AppError::Internal)?
    {
        doc.lane = lane;
    }
    doc.thread();
    Ok(doc)
}

/// Every version of a standing public post, newest first by the author's own stamps (the
/// `/history` page, 2026-10-02) - None for a document that isn't a live public post here. A
/// version's words may no longer be held: a post's superseded bodies were reaped a day after
/// genesis until the same day, and a reader of this says so rather than inventing them.
pub async fn public_versions(db: &Db, doc_id: &[u8; 16]) -> Result<Option<Vec<Version>>, AppError> {
    if public_head(db, doc_id).await?.is_none() {
        return Ok(None);
    }
    let doc = load_doc(db, doc_id).await?;
    if doc.lane != "public" {
        return Ok(None);
    }
    let mut versions: Vec<Version> = doc.versions.into_values().collect();
    versions.sort_by_key(|v| std::cmp::Reverse((v.timestamp_ms, v.hash)));
    Ok(Some(versions))
}

/// The notes view: catch the persisted fold up to the chains, then thread every stored version
/// into per-document DAGs. All DAG judgment - heads, twin and echo folding, the merges - happens
/// here in Rust over the fetched facts; SQL never holds an opinion.
pub async fn materialize(db: &Db, keys: &EpochKeys) -> Result<DocumentsView, AppError> {
    let undecryptable = catch_up(db, keys).await?;

    let rows: Vec<VersionRow> = db
        .fetch_all(
            "SELECT entry_hash, doc_id, parents, title, body_hash, file_hash, format, width,
                    height, duration_ms, thumb_hash, preview_hash, animation, part_of, refs, timestamp_ms, seq,
                    author_pubkey,
                    reply_to_root, reply_to_doc, thread_root_root, thread_root_doc, settled, trusted_only, onward, dated_ms, part_of
             FROM doc_versions",
            (),
        )
        .await
        .context("reading doc versions")
        .map_err(AppError::Internal)?;

    let mut view = DocumentsView { undecryptable, ..Default::default() };
    for row in rows {
        let (doc_id, version) = version_from_row(row)?;
        view.docs.entry(doc_id).or_default().versions.insert(version.hash, version);
    }

    // Lanes ride beside the versions (one per doc, whole): a separate cheap map keeps
    // VersionRow untouched.
    let lanes: Vec<(Vec<u8>, String)> = db
        .fetch_all("SELECT DISTINCT doc_id, lane FROM doc_versions", ())
        .await
        .context("reading doc lanes")
        .map_err(AppError::Internal)?;
    for (doc_id, lane) in lanes {
        if let Ok(id) = <[u8; 16]>::try_from(doc_id.as_slice()) {
            if let Some(doc) = view.docs.get_mut(&id) {
                doc.lane = lane;
            }
        }
    }

    // Thread each doc's DAG - true heads, then the read-time folding.
    for doc in view.docs.values_mut() {
        doc.thread();
    }
    Ok(view)
}

/// ONE document, caught up and threaded: exactly `materialize(..).docs.get(doc_id)`
/// (`load_doc`'s own test pins the equivalence), without fetching and threading every other
/// document to find it. None when no version of it is stored - the view's own absence.
///
/// The single-document reads (a note's detail, body, thumb) used the whole view, and the cost
/// was only seen at scale (2026-10-02): a search page opens a snippet read per result, so 128
/// reads at once each folded a 1500-note persona, queued on its one connection, and every page
/// of that persona waited ten seconds.
pub async fn materialize_one(
    db: &Db,
    keys: &EpochKeys,
    doc_id: &[u8; 16],
) -> Result<Option<Doc>, AppError> {
    catch_up(db, keys).await?;
    let doc = load_doc(db, doc_id).await?;
    Ok((!doc.versions.is_empty()).then_some(doc))
}

/// The last row `doc_versions` holds - its rowid, the order rows were folded in, and its entry
/// hash - for a reader that keeps a mark in it (the ledger, bank.rs).
pub async fn versions_top(db: &Db) -> Result<Option<(i64, Vec<u8>)>, AppError> {
    db.fetch_optional("SELECT rowid, entry_hash FROM doc_versions ORDER BY rowid DESC LIMIT 1", ())
        .await
        .context("reading the last version folded")
        .map_err(AppError::Internal)
}

/// The entry hash of the `doc_versions` row numbered `rowid`, if there is one.
pub async fn version_at(db: &Db, rowid: i64) -> Result<Option<Vec<u8>>, AppError> {
    let row: Option<(Vec<u8>,)> = db
        .fetch_optional("SELECT entry_hash FROM doc_versions WHERE rowid = ?1", (rowid,))
        .await
        .context("reading a version by its row")
        .map_err(AppError::Internal)?;
    Ok(row.map(|(h,)| h))
}

/// Every version folded after the row `rowid`: its document, and its hash.
pub async fn versions_since(db: &Db, rowid: i64) -> Result<Vec<([u8; 16], [u8; 32])>, AppError> {
    let rows: Vec<(Vec<u8>, Vec<u8>)> = db
        .fetch_all("SELECT doc_id, entry_hash FROM doc_versions WHERE rowid > ?1", (rowid,))
        .await
        .context("reading the versions folded since a row")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(doc, hash)| Some((doc.try_into().ok()?, hash.try_into().ok()?)))
        .collect())
}

/// One document's display head as the heads memo keeps it, with the documents its body embeds.
pub struct HeadFacts {
    pub doc_id: [u8; 16],
    pub lane: String,
    pub format: Format,
    pub hash: [u8; 32],
    pub animation: bool,
    pub trusted_only: bool,
    pub refs: Vec<[u8; 16]>,
}

/// Every document's display head, a row each off `doc_heads` (its embeds off the head's
/// version): what a reader asks of all the documents without folding any of them. The memo is
/// read as it stands - the caller catches the view up first.
pub async fn head_facts(db: &Db) -> Result<Vec<HeadFacts>, AppError> {
    type Row = (Vec<u8>, String, Option<i64>, Vec<u8>, i64, i64, Option<Vec<u8>>);
    let rows: Vec<Row> = db
        .fetch_all(
            "SELECT h.doc_id, h.lane, h.format, h.entry_hash, h.animation, h.trusted_only, v.refs
             FROM doc_heads h LEFT JOIN doc_versions v ON v.entry_hash = h.entry_hash",
            (),
        )
        .await
        .context("reading every document's head")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(doc, lane, format, hash, animation, trusted_only, refs)| {
            Some(HeadFacts {
                doc_id: doc.try_into().ok()?,
                lane,
                format: Format::from_wire(format.map(|f| f as u64)),
                hash: hash.try_into().ok()?,
                animation: animation != 0,
                trusted_only: trusted_only != 0,
                refs: refs.unwrap_or_default().as_chunks::<16>().0.to_vec(),
            })
        })
        .collect())
}

/// The view's memo brought up to date, and nothing read from it: for a reader that then asks
/// `doc_versions` its own question (the ledger's "what's new since my mark", bank.rs).
pub async fn caught_up(db: &Db, keys: &EpochKeys) -> Result<(), AppError> {
    catch_up(db, keys).await.map(|_| ())
}

/// A few documents of the view, caught up once and threaded each (`materialize_one`'s, for a
/// handful): the ones a reader knows changed, without the rest.
pub async fn materialize_some(
    db: &Db,
    keys: &EpochKeys,
    doc_ids: &BTreeSet<[u8; 16]>,
) -> Result<DocumentsView, AppError> {
    let undecryptable = catch_up(db, keys).await?;
    let mut view = DocumentsView { undecryptable, ..Default::default() };
    for doc_id in doc_ids {
        let doc = load_doc(db, doc_id).await?;
        if !doc.versions.is_empty() {
            view.docs.insert(*doc_id, doc);
        }
    }
    Ok(view)
}

/// One blob a stored version names, with what the version says of itself: its format (a
/// `doc_format` id; `None` is plain text) and its lane.
pub struct VersionBlob {
    pub doc: [u8; 16],
    pub hash: [u8; 32],
    pub format: Option<u64>,
    pub public: bool,
}

/// Every blob each stored version names - its body, and its thumbnail and preview when it has
/// them - both lanes, deleted documents too (their bytes are still held). A thumbnail or preview
/// carries its version's format: it is part of what that picture or video takes.
/// What the storage tally (storage.rs) sizes: one read of the persisted fold, nothing decrypted
/// and no catch-up - a version folded later moves the persona's files, and the next tally sees it.
/// (`blob_refs` is the reaper's mark: hashes alone, fold first.)
pub async fn version_blobs(db: &Db) -> Result<Vec<VersionBlob>, AppError> {
    /// (doc_id, body, thumb, preview, format, lane), as the versions row holds them.
    type BlobRow = (Vec<u8>, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>, Option<i64>, String);
    let rows: Vec<BlobRow> = db
        .fetch_all(
            "SELECT doc_id, file_hash, thumb_hash, preview_hash, format, lane FROM doc_versions",
            (),
        )
        .await
        .context("reading the blobs the versions name")
        .map_err(AppError::Internal)?;
    let mut out = Vec::new();
    for (doc, body, thumb, preview, format, lane) in rows {
        let Ok(doc) = <[u8; 16]>::try_from(doc.as_slice()) else { continue };
        let format = format.and_then(|f| u64::try_from(f).ok());
        let public = lane == "public";
        for hash in [Some(body), thumb, preview].into_iter().flatten() {
            if let Ok(hash) = <[u8; 32]>::try_from(hash.as_slice()) {
                out.push(VersionBlob { doc, hash, format, public });
            }
        }
    }
    Ok(out)
}

/// Which of `ids` this persona holds any version of - `materialize(..).docs.contains_key`, per
/// id, one indexed probe each instead of the whole view (the embed checks of a publish or a
/// chat line, which name a handful of documents among thousands).
pub async fn held_of(
    db: &Db,
    keys: &EpochKeys,
    ids: &[[u8; 16]],
) -> Result<BTreeSet<[u8; 16]>, AppError> {
    catch_up(db, keys).await?;
    let mut held = BTreeSet::new();
    for id in ids {
        if held.contains(id) {
            continue;
        }
        let found: Option<(i64,)> = db
            .fetch_optional("SELECT 1 FROM doc_versions WHERE doc_id = ?1 LIMIT 1", (id.to_vec(),))
            .await
            .context("probing one document")
            .map_err(AppError::Internal)?;
        if found.is_some() {
            held.insert(*id);
        }
    }
    Ok(held)
}

// ---------------------------------------------------------------------------------------------
// The memoized list read (doc_heads). One row per document, written by refresh_doc_heads above;
// these readers catch the fold up (which re-memoizes whatever changed) and then read rows back -
// no full-view fold on the list path.

/// One document's memoized display state, as `doc_heads` holds it. Claimed stamps only
/// (`genesis_ms`, `head_ms`) - received_at never appears here: it isn't replay-stable and the
/// sync model must not leak into display ordering.
#[derive(Debug, Clone)]
pub struct DocHeadRow {
    pub doc_id: [u8; 16],
    /// The display head's version hash.
    pub head: [u8; 32],
    pub title: String,
    /// Raw wire format id (`Format::from_wire` reads it).
    pub format: Option<u64>,
    /// The display head's body blob hash in the file layer - what the private body door serves
    /// and names its ETag after (2026-10-03), straight off this row.
    pub file_hash: [u8; 32],
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub thumb_hash: Option<[u8; 32]>,
    pub preview_hash: Option<[u8; 32]>,
    /// A silent loop (header key 18).
    pub animation: bool,
    pub logical_heads: usize,
    pub diverged: bool,
    /// Claimed stamp of the parentless/earliest version (the `created` ordering).
    pub genesis_ms: i64,
    /// The display head's claimed stamp (the `modified` ordering).
    pub head_ms: i64,
}

/// Row shape of the doc_heads read, in SELECT order.
type HeadTuple = (
    Vec<u8>,         // doc_id
    Vec<u8>,         // entry_hash
    String,          // title
    Option<i64>,     // format
    Vec<u8>,         // file_hash
    Option<i64>,     // width
    Option<i64>,     // height
    Option<i64>,     // duration_ms
    Option<Vec<u8>>, // thumb_hash
    Option<Vec<u8>>, // preview_hash
    i64,             // animation (header key 18)
    Option<Vec<u8>>, // part_of (header key 19)
    i64,             // logical_heads
    i64,             // diverged
    i64,             // genesis_ms
    i64,             // head_ms
);

const HEAD_COLUMNS: &str = "doc_id, entry_hash, title, format, file_hash, width, height, \
                            duration_ms, thumb_hash, preview_hash, animation, part_of, logical_heads, diverged, \
                            genesis_ms, head_ms";

fn head_row(tuple: HeadTuple) -> Result<DocHeadRow, AppError> {
    let (
        doc_id,
        entry_hash,
        title,
        format,
        file_hash,
        width,
        height,
        duration_ms,
        thumb_hash,
        preview_hash,
        animation,
        _part_of, // the private list never asks; the public shelf reads it through PublicDoc
        logical_heads,
        diverged,
        genesis_ms,
        head_ms,
    ) = tuple;
    Ok(DocHeadRow {
        doc_id: doc_id
            .try_into()
            .map_err(|_| AppError::Internal(anyhow!("corrupt doc_id in doc_heads")))?,
        head: hash32(&entry_hash)?,
        title,
        format: format.map(|f| f as u64),
        file_hash: hash32(&file_hash)?,
        width: width.map(|w| w as u32),
        height: height.map(|h| h as u32),
        duration_ms: duration_ms.map(|d| d as u64),
        thumb_hash: thumb_hash.as_deref().map(hash32).transpose()?,
        preview_hash: preview_hash.as_deref().map(hash32).transpose()?,
        animation: animation != 0,
        logical_heads: logical_heads as usize,
        diverged: diverged != 0,
        genesis_ms,
        head_ms,
    })
}

/// The docs-list read: every document's memoized row, newest head first, current to the chains
/// (the catch-up re-memoizes whatever changed first). Returns the rows plus the undecryptable
/// count - the same figure `materialize` reports, for the same reason (watermarks never pass an
/// unopenable header).
pub async fn list_heads(db: &Db, keys: &EpochKeys) -> Result<(Vec<DocHeadRow>, usize), AppError> {
    // Kept against `doc_heads` (plans/CACHE.md, Stage 8): every docs list, by-tag and by-bucket
    // read, and the stream's gather, read every private head row.
    static KEPT: crate::db::KeptByWrites<(std::sync::Arc<Vec<DocHeadRow>>, usize)> =
        crate::db::KeptByWrites::new(&["doc_heads"]);
    let undecryptable = catch_up(db, keys).await?;
    let stamp = KEPT.stamp(db);
    if let Some((rows, kept_undecryptable)) = KEPT.get(db, stamp) {
        if kept_undecryptable == undecryptable {
            return Ok((rows.as_ref().clone(), undecryptable));
        }
    }
    let rows = read_list_heads(db).await?;
    KEPT.keep(db, stamp, (std::sync::Arc::new(rows.clone()), undecryptable));
    Ok((rows, undecryptable))
}

async fn read_list_heads(db: &Db) -> Result<Vec<DocHeadRow>, AppError> {
    let rows: Vec<HeadTuple> = db
        .fetch_all(
            // The list surface is the PRIVATE workspace (notes, buckets, All): public-lane
            // documents have their own doors (the /id serving routes) and never appear here.
            &format!(
                "SELECT {HEAD_COLUMNS} FROM doc_heads WHERE lane = 'private'                  ORDER BY head_ms DESC, doc_id"
            ),
            (),
        )
        .await
        .context("reading doc heads")
        .map_err(AppError::Internal)?;
    rows.into_iter().map(head_row).collect::<Result<_, _>>()
}

/// Memoized rows for a specific set of documents (the docs-by-tag read), current to the chains.
/// Unknown doc_ids (annotated but never held, or nothing decrypted yet) are simply absent.
/// Ordering is the caller's: the tag query decides `modified` vs `created` over claimed stamps.
pub async fn heads_for(
    db: &Db,
    keys: &EpochKeys,
    doc_ids: &[[u8; 16]],
) -> Result<Vec<DocHeadRow>, AppError> {
    catch_up(db, keys).await?;
    // A few hundred ids a statement, not one each (2026-10-13: a notebook's tree read asked once
    // per document, ~400 statements, and each one queued for the persona's connection on its own
    // - 7-13 s of a live tree read). The rows come back in the order asked, a repeat repeated.
    let mut found: HashMap<[u8; 16], DocHeadRow> = HashMap::new();
    let wanted: BTreeSet<[u8; 16]> = doc_ids.iter().copied().collect();
    let wanted: Vec<[u8; 16]> = wanted.into_iter().collect();
    for chunk in wanted.chunks(HEADS_A_STATEMENT) {
        let marks = vec!["?"; chunk.len()].join(",");
        let params: Vec<turso::Value> =
            chunk.iter().map(|id| turso::Value::Blob(id.to_vec())).collect();
        let tuples: Vec<HeadTuple> = db
            .fetch_all(
                &format!("SELECT {HEAD_COLUMNS} FROM doc_heads WHERE doc_id IN ({marks})"),
                turso::params_from_iter(params),
            )
            .await
            .context("reading doc heads by id")
            .map_err(AppError::Internal)?;
        for tuple in tuples {
            let row = head_row(tuple)?;
            found.insert(row.doc_id, row);
        }
    }
    Ok(doc_ids.iter().filter_map(|id| found.get(id).cloned()).collect())
}

/// How many ids `heads_for` asks after in one statement: well inside every SQLite build's limit
/// on a statement's parameters.
const HEADS_A_STATEMENT: usize = 500;

// ---------------------------------------------------------------------------------------------
// The search index: doc_search, a token-bag materialized view.

/// One document's search row: the unique normalized words of its title, resolved body, and
/// annotation text, space-joined. The browser mirror holds these and queries them locally
/// (NEXT_STEPS, Where search lives - settled 2026-07-25).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchRow {
    pub doc_id: String,
    pub tokens: String,
    /// The links its body makes (2026-09-30, the Writer's Links column): what the column lists as
    /// outgoing, and - inverted across every row - as incoming.
    pub links: Vec<crate::record::bake::DocLink>,
}

/// Every document's links as the search index last stored them - no refresh, no body opened: for a
/// question that a beat-old answer serves (the bank's "link two notes" contract, 2026-10-04).
pub async fn stored_links(
    db: &Db,
) -> Result<Vec<([u8; 16], Vec<crate::record::bake::DocLink>)>, AppError> {
    let rows: Vec<(Vec<u8>, String)> = db
        .fetch_all("SELECT doc_id, links FROM doc_search WHERE links <> '[]'", ())
        .await
        .context("reading stored links")
        .map_err(AppError::Internal)?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, links)| {
            let id: [u8; 16] = id.try_into().ok()?;
            Some((id, serde_json::from_str(&links).unwrap_or_default()))
        })
        .collect())
}

/// Normalize text into the bag: lowercase alphanumeric runs, 2..=32 chars. Unicode-aware
/// (`char::is_alphanumeric`), so accented words and CJK runs index as written.
pub(crate) fn tokenize_into(text: &str, out: &mut std::collections::BTreeSet<String>) {
    for run in text.split(|c: char| !c.is_alphanumeric()) {
        if run.is_empty() {
            continue;
        }
        let token = run.to_lowercase();
        let len = token.chars().count();
        if (2..=32).contains(&len) {
            out.insert(token);
        }
    }
}

/// Current search rows for every document, refreshing stale ones first - the same
/// catch-up-on-read discipline as every view. Staleness is a fingerprint over exactly the
/// inputs that change a doc's tokens: the logical-head set (`heads_fp` - the SET, not the
/// count: raced resolutions rotate it invisibly otherwise), which head bodies are locally
/// present (a body arriving by backfill must re-index - headers travel ahead of bodies), the
/// title, and the annotation text. Only stale docs pay for materialization and body reads;
/// a clean pass is one query and some hashing.
pub async fn search_rows(
    db: &Db,
    keys: &EpochKeys,
    files: &FileStore,
    annots: &BTreeMap<[u8; 16], String>,
    root_hex: &str,
) -> Result<Vec<SearchRow>, AppError> {
    catch_up(db, keys).await?;
    // (doc_id, title, heads_fp, head_bodies) - the search index's staleness inputs per doc.
    type SearchHead = (Vec<u8>, String, Vec<u8>, Vec<u8>);
    let heads: Vec<SearchHead> = db
        .fetch_all("SELECT doc_id, title, heads_fp, head_bodies FROM doc_heads", ())
        .await
        .context("reading heads for search")
        .map_err(AppError::Internal)?;
    let cached: BTreeMap<Vec<u8>, (Vec<u8>, String, String)> = db
        .fetch_all::<(Vec<u8>, Vec<u8>, String, String)>(
            "SELECT doc_id, fp, tokens, links FROM doc_search",
            (),
        )
        .await
        .context("reading search rows")
        .map_err(AppError::Internal)?
        .into_iter()
        .map(|(id, fp, tokens, links)| (id, (fp, tokens, links)))
        .collect();

    let mut out = Vec::new();
    let mut stale: Vec<([u8; 16], Vec<u8>, String)> = Vec::new(); // (id, fp, title)
    for (doc_id, title, heads_fp, head_bodies) in heads {
        let id: [u8; 16] = doc_id
            .as_slice()
            .try_into()
            .map_err(|_| AppError::Internal(anyhow!("corrupt doc_id in doc_heads")))?;
        let annot_text = annots.get(&id).map(String::as_str).unwrap_or("");
        let fingerprint = |present: &[bool]| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&heads_fp);
            for p in present {
                hasher.update(&[*p as u8]);
            }
            hasher.update(title.as_bytes());
            hasher.update(&[0xff]); // title/annot seam: "ab"+"c" must not equal "a"+"bc"
            hasher.update(annot_text.as_bytes());
            hasher.finalize().as_bytes().to_vec()
        };
        // Which bodies are here is part of the fingerprint (a body that arrives re-indexes its
        // words), but asking costs a round trip to the node-wide blob store per document - and
        // this ran per document on every call, one after another (Curtis, 2026-10-03: a 30 s
        // notebook tree read, every other request queued behind it). So first the fingerprint as
        // if every body were here: a row indexed whole, its inputs unchanged, matches it and is
        // fresh with no question asked. Only a changed document, or one indexed while a body was
        // missing, asks the store - and its fingerprint is exactly what it always was.
        let slots = head_bodies.chunks(32).count();
        let whole = fingerprint(&vec![true; slots]);
        let fp = if cached.get(&doc_id).is_some_and(|(have, _, _)| *have == whole) {
            whole
        } else {
            let mut present = Vec::with_capacity(slots);
            for chunk in head_bodies.chunks(32) {
                present.push(match <[u8; 32]>::try_from(chunk) {
                    Ok(h) => files.has(iroh_blobs::Hash::from_bytes(h)).await,
                    Err(_) => false,
                });
            }
            fingerprint(&present)
        };
        match cached.get(&doc_id) {
            Some((have, tokens, links)) if *have == fp => out.push(SearchRow {
                doc_id: hex::encode(id),
                tokens: tokens.clone(),
                links: serde_json::from_str(links).unwrap_or_default(),
            }),
            _ => stale.push((id, fp, title)),
        }
    }

    if !stale.is_empty() {
        // Per STALE document rather than the whole corpus: the loop already pays a body
        // decrypt per document (`resolve`), so the threading may as well be scoped the same
        // way - and a re-index of two changed notes stops threading two thousand unchanged
        // ones. `catch_up` ran above via the `doc_heads` read that produced `stale`.
        for (id, fp, title) in stale {
            let mut tokens = std::collections::BTreeSet::new();
            tokenize_into(&title, &mut tokens);
            if let Some(annot_text) = annots.get(&id) {
                tokenize_into(annot_text, &mut tokens);
            }
            let mut links = Vec::new();
            let mut words: Option<i64> = None;
            let doc = load_doc(db, &id).await?;
            if !doc.versions.is_empty() {
                // Empty device-name map: conflict labels' device names are presentation,
                // not content - close enough for an index either way.
                let resolved = resolve(files, keys, &doc, &BTreeMap::new()).await?;
                // Words only: a drawing's body is strokes (DRAWING.md) - ids and colours are not
                // anything a person searches for - so a drawing is found by its title and tags.
                let is_words = Format::from_wire(doc.display_head().and_then(|v| v.header.format))
                    .is_mergeable_text();
                if let Some(body) = resolved.body.as_ref().filter(|_| is_words) {
                    tokenize_into(body, &mut tokens);
                    words = Some(word_count(body));
                }
                // Links are Marquee's: a plain page's brackets are only brackets.
                let marquee = Format::from_wire(doc.display_head().and_then(|v| v.header.format))
                    == Format::Marquee;
                if let Some(body) = resolved.body.as_ref().filter(|_| marquee) {
                    links = crate::record::bake::doc_links(body, root_hex);
                }
            }
            let tokens = tokens.into_iter().collect::<Vec<_>>().join(" ");
            let links_json = serde_json::to_string(&links).unwrap_or_else(|_| "[]".to_string());
            db.execute(
                "INSERT INTO doc_search (doc_id, fp, tokens, links, words) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(doc_id) DO UPDATE SET fp = excluded.fp, tokens = excluded.tokens, links = excluded.links, words = excluded.words",
                (id.to_vec(), fp, tokens.clone(), links_json, words),
            )
            .await
            .context("writing search row")
            .map_err(AppError::Internal)?;
            out.push(SearchRow { doc_id: hex::encode(id), tokens, links });
        }
    }
    out.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
    Ok(out)
}

/// Is any of these blobs named by one of the persona's public documents, in the chains held here?
/// No for a persona whose chains this node doesn't hold.
pub async fn any_public_body(
    state: &crate::AppState,
    root_hex: &str,
    hashes: &[iroh_blobs::Hash],
) -> bool {
    if hashes.is_empty() {
        return false;
    }
    let Ok(db) = state.user_dbs.held(root_hex).await else { return false };
    for hash in hashes {
        let row: anyhow::Result<Option<(i64,)>> = db
            .fetch_optional(
                "SELECT 1 FROM doc_versions WHERE lane = 'public'
                 AND (file_hash = ?1 OR thumb_hash = ?1 OR preview_hash = ?1) LIMIT 1",
                (hash.as_bytes().to_vec(),),
            )
            .await;
        match row {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(root = %root_hex, error = ?e, "asking whose lane a body is in failed")
            }
        }
    }
    false
}

/// After a sync: fetch, from the peer we just exchanged with, every referenced body we lack.
/// Headers ride entry sync; bodies ride iroh-blobs - this is the pass that joins them. Runs on
/// BOTH sides of an exchange (2026-07-25): the initiator inline after its exchange, the
/// responder as a spawned dial-back to the peer that just delivered headers - "catch up on
/// the next initiated sync" left the receiving node's editors staring at null bodies for a
/// whole anti-entropy interval, since eager push makes the writer the initiator.
/// Best-effort by design: a body that doesn't land now is fetchable on any later sync, so
/// nothing here may fail the exchange.
pub async fn fetch_missing_bodies(
    state: &crate::AppState,
    root_hex: &str,
    provider: impl Into<crate::files::Provider>,
) -> u64 {
    let provider = provider.into();
    // Test-only, LOCAL_TEST-gated: hold the body lane open for a beat so the multi-hop race
    // (headers pushed onward before their bodies arrive here) can be made deterministic
    // instead of lucky - the fanout probe sets this on the middle node. Production ignores it.
    if state.config.local_test {
        if let Some(ms) =
            std::env::var("RINGTOME_TEST_BODY_LAG_MS").ok().and_then(|v| v.parse::<u64>().ok())
        {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
    }
    let result: anyhow::Result<u64> = async {
        let db = state.user_dbs.held(root_hex).await?;
        let mut missing: Vec<iroh_blobs::Hash> = Vec::new();

        // The PUBLIC lane first, KEYLESS: any node holding public headers may fetch the
        // bytes they name - the blobs are plaintext-public and the hash is the capability.
        // This is what carries a foreign persona's avatar across on fetch-and-serve; the
        // old key-gated bail sat above this walk and starved it (field-found 2026-08-03:
        // names crossed, faces didn't).
        catch_up_public_lane(&db).await?;
        // Tagged songs' audio, on a node whose operator refuses it (rights.rs, the fence): never
        // fetched. Their thumbnails still are.
        let mut fenced = crate::rights::fenced_hashes(state, root_hex, Some(&db)).await?;
        // And the kinds everyone here who follows them declined ("do not sync video from this
        // user"): not fetched either.
        fenced
            .extend(crate::net::subscriptions::declined_hashes(state, root_hex, Some(&db)).await?);
        type BodyRefs = (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>);
        let public_rows: Vec<BodyRefs> = db
            .fetch_all(
                "SELECT file_hash, thumb_hash, preview_hash FROM doc_versions
                 WHERE lane = 'public'",
                (),
            )
            .await
            .context("reading public body refs")?;
        for (file, thumb, preview) in public_rows {
            for bytes in [Some(file), thumb, preview].into_iter().flatten() {
                if let Ok(h) = <[u8; 32]>::try_from(bytes.as_slice()) {
                    if fenced.contains(&h) {
                        continue;
                    }
                    let hash = iroh_blobs::Hash::from_bytes(h);
                    if !missing.contains(&hash) && !state.files.has(hash).await {
                        missing.push(hash);
                    }
                }
            }
        }
        // Pinned first (PROJECT_PLAN's Peeks, ruling 13): on a slow link the top of the author's page
        // fills before the backlog. The author's pins, their bodies moved to the front.
        if !missing.is_empty() {
            let mut front: Vec<iroh_blobs::Hash> = Vec::new();
            for doc_id in crate::record::imaol::pinned_docs(&db, root_hex).await.unwrap_or_default()
            {
                if let Ok(Some(head)) = public_head(&db, &doc_id).await {
                    for h in std::iter::once(head.file_hash).chain(head.thumb_hash) {
                        let hash = iroh_blobs::Hash::from_bytes(h);
                        if missing.contains(&hash) && !front.contains(&hash) {
                            front.push(hash);
                        }
                    }
                }
            }
            if !front.is_empty() {
                missing.retain(|h| !front.contains(h));
                missing.splice(0..0, front);
            }
        }

        let public = missing.len();

        // The PRIVATE lane needs this node's own keys to even read which bodies exist -
        // agented identities only.
        if let Some(leaf) =
            crate::identity::load_node_leaf_key(&state.node_db, &state.keystore, root_hex).await?
        {
            let leaf_pub = leaf.verifying_key().to_bytes();
            let enc =
                crate::record::private::load_enc_keypair(&state.keystore, &hex::encode(leaf_pub))?;
            let keys = crate::record::private::unseal_epoch_keys(&db, &leaf_pub, &enc).await?;
            let view = materialize(&db, &keys).await?;
            for doc in view.docs.values() {
                for version in doc.versions.values() {
                    // A version references its body, and (for media) sibling thumbnail and
                    // preview blobs. All ride iroh-blobs and any may be absent; fetch
                    // whichever we lack.
                    let mut refs = vec![version.header.file_hash];
                    refs.extend(version.header.thumb_hash);
                    refs.extend(version.header.preview_hash);
                    for hash in refs.into_iter().map(iroh_blobs::Hash::from_bytes) {
                        if !missing.contains(&hash) && !state.files.has(hash).await {
                            missing.push(hash);
                        }
                    }
                }
            }
        }
        let fetched = if missing.is_empty() {
            0u64
        } else {
            state.files.fetch_many(&state.endpoint, provider, &missing).await as u64
        };

        // The gravedigger's ledger (net::bodies): whatever is STILL absent after this attempt
        // is recorded, and whatever landed - here or by any other path - clears. This is the
        // one write that turns the walk's throwaway computation into recoverable knowledge;
        // without it, a follower that lost the multi-hop race and then missed the poke stayed
        // bodiless until the author's next post.
        let mut still: Vec<[u8; 32]> = Vec::new();
        for hash in &missing {
            if !state.files.has(*hash).await {
                still.push(*hash.as_bytes());
            }
        }
        // ...and leaves the shelf's wants alone: this persona's fragments are wanted by their own
        // intake, and this walk can't see them (`fragments::blob_refs_of`).
        let shelf = crate::fragments::blob_refs_of(&state.node_db, root_hex).await?;
        crate::net::bodies::reconcile(&state.node_db, root_hex, &still, &shelf).await?;
        // Public bytes only: a private note's body is nothing a follower's node is waiting for, and
        // dialing them all at each one would tell them when its author writes.
        if missing[..public].iter().any(|h| !still.contains(h.as_bytes())) {
            crate::fanout::bodies_landed(state, root_hex);
        }
        Ok(fetched)
    }
    .await;

    match result {
        Ok(n) => {
            if n > 0 {
                // Bodies arrived without any frontier moving - tell the views' listeners
                // (the live-cache stream cursor mixes this in; the search index re-checks
                // body presence on the refresh it triggers).
                state.view_epochs.bump(root_hex);
            }
            n
        }
        Err(e) => {
            tracing::warn!(root = %root_hex, "body fetch after sync failed: {e:#}");
            0
        }
    }
}

/// The synthesized "current text" of a document - what an editor opens (NOTES_APP, The sync
/// model: conflicts are presented IN the document; there is no merge UI, ever).
#[derive(Debug, PartialEq, Eq)]
pub enum Resolution {
    /// One logical head: its body, verbatim.
    Single,
    /// Divergence resolved by clean three-way merge: edits didn't overlap, every line from
    /// both sides is present. The field-wise title merge rides along: a title renamed on one side while the body
    /// changed on the other merges field-wise.
    Merged,
    /// Genuine overlap: the body carries the conflict inline, git-style, with device labels.
    /// The user resolves by editing - the tangle is text, never a UI.
    Conflict,
}

#[derive(Debug)]
pub struct ResolvedDoc {
    pub resolution: Resolution,
    pub title: String,
    /// `None` only when bodies this resolution needs aren't on this node yet.
    pub body: Option<String>,
}

/// Millis-since-epoch to a compact UTC stamp ("2026-07-25 03:12") - zero deps, Hinnant's
/// civil-from-days. Baked into synthesized conflict text, so it must be deterministic and
/// timezone-free; friendlier relative phrasing ("yesterday 9pm") is a client rendering someday.
pub(crate) fn civil_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (h, mi) = (tod / 3600, (tod % 3600) / 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}")
}

/// A conflict side's "which device" - device names at last (NOTES_APP promised "from your
/// phone, yesterday 9pm"; chains are per-device, so attribution is free). Falls back to the
/// shortcode for unnamed keys.
fn side_who(v: &Version, names: &BTreeMap<[u8; 32], String>) -> String {
    let who = names
        .get(&v.author)
        .cloned()
        .unwrap_or_else(|| format!("computer {}", hex::encode(&v.author[..2])));
    format!("from {who}")
}

/// Which device *and* when, in one string - the shape for plaintext's git-style marker lines,
/// which have a single label slot. Marquee splits the same facts across `label` and `when`
/// attrs instead (both rendered verbatim, side by side).
fn side_label(v: &Version, names: &BTreeMap<[u8; 32], String>) -> String {
    format!("{}, {}", side_who(v, names), civil_utc(v.timestamp_ms))
}

/// The opening line of one Marquee variant - the attr shape is the renderers' contract:
/// `label` and `when` are advisory display text shown verbatim, so `when` is civil time.
fn variant_open(v: &Version, names: &BTreeMap<[u8; 32], String>) -> String {
    format!(":::variant label=\"{}\" when=\"{}\"\n", side_who(v, names), civil_utc(v.timestamp_ms))
}

/// One stretch of an N-way merge: lines every head agrees on, or a region where two-plus
/// heads propose different text.
enum Segment {
    Agreed(Vec<String>),
    /// Distinct proposals in house order, deduped by text - two heads that wrote the same
    /// words for a region agree, and their proposal folds to one variant labeled by the
    /// earliest head carrying it (the same logical-folding spirit as twin heads). The index
    /// is into the resolver's sorted head list.
    Disputed(Vec<(usize, Vec<String>)>),
}

/// The edit runs of one side against the base: contiguous stretches of non-context patch
/// lines, as (base_start, base_end, replacement_lines). Half-open 0-indexed base ranges; a
/// pure insertion is the empty range at its insertion point.
fn edit_runs(base: &str, side: &str) -> Vec<(usize, usize, Vec<String>)> {
    let patch = diffy::create_patch(base, side);
    let mut runs = Vec::new();
    for hunk in patch.hunks() {
        // Unified-diff ranges are 1-indexed; the 0-start form only appears for an empty
        // base, where 0 is already the right 0-indexed position.
        let mut ix = hunk.old_range().start().saturating_sub(1);
        let mut run: Option<(usize, usize, Vec<String>)> = None;
        for line in hunk.lines() {
            match line {
                diffy::Line::Context(_) => {
                    if let Some(r) = run.take() {
                        runs.push(r);
                    }
                    ix += 1;
                }
                diffy::Line::Delete(_) => {
                    let r = run.get_or_insert((ix, ix, Vec::new()));
                    ix += 1;
                    r.1 = ix;
                }
                diffy::Line::Insert(t) => {
                    run.get_or_insert((ix, ix, Vec::new()))
                        .2
                        .push(t.strip_suffix('\n').unwrap_or(t).to_string());
                }
            }
        }
        if let Some(r) = run.take() {
            runs.push(r);
        }
    }
    runs
}

/// One side's text for a base region, reconstructed by splicing its edit runs into the base
/// slice. A side with no runs in the region returns the base slice itself - "left it alone".
fn splice(
    base_lines: &[&str],
    runs: &[(usize, usize, Vec<String>)],
    rs: usize,
    re: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = rs;
    for (s, e, repl) in runs.iter().filter(|(s, e, _)| rs <= *s && *e <= re) {
        out.extend(base_lines[cursor..*s].iter().map(|l| l.to_string()));
        out.extend(repl.iter().cloned());
        cursor = *e;
    }
    out.extend(base_lines[cursor..re].iter().map(|l| l.to_string()));
    out
}

/// Line-level N-way merge over a single shared base - what three-plus devices editing the
/// same document simultaneously produce when they all forked from one version (amended
/// 2026-07-25; before this, three-plus heads *always* degraded to the whole-document
/// conflict, field-reported when three computers changed one paragraph and got walls).
/// Each head is diffed against the base independently; edit runs whose base ranges overlap
/// or *touch* are grouped into one disputed region (touching is deliberate: adjacent edits
/// have no agreed line between them to anchor a seam, so they conflict, as in git);
/// everywhere else the heads merge clean - including fully clean when all edits are
/// disjoint, a case the old degradation falsely conflicted. Deterministic: heads arrive in
/// house order and diffy is deterministic over its inputs.
fn align_heads(base: &str, sides: &[&str]) -> Vec<Segment> {
    let base_lines: Vec<&str> = base.lines().collect();
    let per_side: Vec<Vec<(usize, usize, Vec<String>)>> =
        sides.iter().map(|s| edit_runs(base, s)).collect();

    let mut all: Vec<(usize, usize)> =
        per_side.iter().flat_map(|runs| runs.iter().map(|(s, e, _)| (*s, *e))).collect();
    all.sort_unstable();
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for (s, e) in all {
        match groups.last_mut() {
            Some((_, ge)) if s <= *ge => *ge = (*ge).max(e),
            _ => groups.push((s, e)),
        }
    }

    let owned = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
    let mut segments = Vec::new();
    let mut cursor = 0;
    for (rs, re) in groups {
        if rs > cursor {
            segments.push(Segment::Agreed(owned(&base_lines[cursor..rs])));
        }
        let base_slice = owned(&base_lines[rs..re]);
        let mut distinct: Vec<(usize, Vec<String>)> = Vec::new();
        for (side, runs) in per_side.iter().enumerate() {
            let prop = splice(&base_lines, runs, rs, re);
            if prop == base_slice || distinct.iter().any(|(_, p)| *p == prop) {
                continue;
            }
            distinct.push((side, prop));
        }
        segments.push(match distinct.len() {
            0 => Segment::Agreed(base_slice), // unreachable: a group implies an edit
            1 => Segment::Agreed(distinct.pop().map(|(_, p)| p).unwrap_or(base_slice)),
            _ => Segment::Disputed(distinct),
        });
        cursor = re;
    }
    if cursor < base_lines.len() {
        segments.push(Segment::Agreed(owned(&base_lines[cursor..])));
    }
    segments
}

/// The N-way merge's presentation, format-dispatched exactly like the two-head forms:
/// disputed regions wear plaintext's marker chain (one `<<<<<<<` per side, the house shape
/// from the whole-document form) or Marquee's `:::conflict`/`:::variant` scaffolding.
fn render_segments(
    format: Format,
    segments: &[Segment],
    heads: &[&Version],
    names: &BTreeMap<[u8; 32], String>,
) -> String {
    let mut out = String::new();
    let push_lines = |out: &mut String, lines: &[String]| {
        for l in lines {
            out.push_str(l);
            out.push('\n');
        }
    };
    for seg in segments {
        match seg {
            Segment::Agreed(lines) => push_lines(&mut out, lines),
            Segment::Disputed(props) => match format {
                Format::Plaintext => {
                    for (i, (side, lines)) in props.iter().enumerate() {
                        out.push_str(&format!("<<<<<<< {}\n", side_label(heads[*side], names)));
                        push_lines(&mut out, lines);
                        out.push_str(if i + 1 == props.len() { ">>>>>>>\n" } else { "=======\n" });
                    }
                }
                Format::Marquee | Format::Room => {
                    out.push_str(":::conflict\n");
                    for (side, lines) in props {
                        out.push_str(&variant_open(heads[*side], names));
                        push_lines(&mut out, lines);
                        out.push_str("::: variant\n");
                    }
                    out.push_str("::: conflict\n");
                }
                Format::Avif
                | Format::Apng
                | Format::WebmAv1
                | Format::OggOpus
                | Format::Book
                | Format::Mixtape
                | Format::Drawing => {
                    unreachable!("media and drawings never reach text merge")
                }
            },
        }
    }
    out
}

/// Present a conflict as *whole* alternatives - the degraded shape used when a merge can't
/// run: no single fork point for the head set (criss-cross among three-plus heads), or a
/// missing body. Lossless as ever. Text only: `resolve` returns before this for media
/// (which has no synthesized-text conflict).
fn whole_version_conflict(
    format: Format,
    sides: &[(&Version, String)],
    names: &BTreeMap<[u8; 32], String>,
) -> String {
    match format {
        Format::Avif
        | Format::Apng
        | Format::WebmAv1
        | Format::OggOpus
        | Format::Book
        | Format::Mixtape
        | Format::Drawing => {
            unreachable!("media conflicts are keep-both and drawings merge stroke-wise: never synthesized text")
        }
        // Git-style marker fences: every side in full.
        Format::Plaintext => {
            let mut out = String::new();
            for (i, (v, body)) in sides.iter().enumerate() {
                out.push_str(&format!("<<<<<<< {}\n", side_label(v, names)));
                out.push_str(body);
                if !body.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(if i + 1 == sides.len() { ">>>>>>>\n" } else { "=======\n" });
            }
            out
        }
        // Marquee vocabulary: a `:::conflict` wrapping one `:::variant` per side - the names
        // the renderers actually ship ("version" was judged overloaded, over in marquee; the
        // mq-conflict/mq-variant class contract is shared by both renderers). `label` and
        // `when` are advisory display text shown VERBATIM, so `when` carries civil time, not
        // epoch ms. An unknowing renderer shrugs and shows every variant's children in full -
        // the degraded conflict is still a lossless conflict.
        Format::Marquee | Format::Room => {
            let mut out = String::from(":::conflict\n");
            for (v, body) in sides {
                out.push_str(&variant_open(v, names));
                out.push_str(body);
                if !body.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("::: variant\n");
            }
            out.push_str("::: conflict\n");
            out
        }
    }
}

/// Synthesize the document's current text from its logical heads. Deterministic over chain
/// data + bodies alone, so every device derives the same answer; nothing is written -
/// resolution commits when the user next saves (parents = all DAG heads).
pub async fn resolve(
    files: &FileStore,
    keys: &EpochKeys,
    doc: &Doc,
    names: &BTreeMap<[u8; 32], String>,
) -> Result<ResolvedDoc, AppError> {
    // Deterministic side order: oldest claimed stamp first (hash tiebreak).
    let mut heads: Vec<&Version> =
        doc.logical_heads.iter().filter_map(|h| doc.versions.get(h)).collect();
    heads.sort_by_key(|v| (v.timestamp_ms, v.hash));

    let display_title = doc.display_head().map(|v| v.header.title.clone()).unwrap_or_default();
    // The document's format governs presentation. Read from the display head; a document's
    // versions all carry the same format.
    let format = Format::from_wire(doc.display_head().and_then(|v| v.header.format));

    // A drawing merges stroke-wise (drawing.rs, DRAWING.md): every head's strokes together, minus
    // every head's undone, so there is never a conflict - one head reads back canonical, two or
    // more read back merged, and the next save heals the fork.
    if format == Format::Drawing {
        let mut bodies = Vec::new();
        for v in &heads {
            let Some(body) = read_body(files, keys, v).await? else {
                return Ok(ResolvedDoc {
                    resolution: Resolution::Single,
                    title: display_title,
                    body: None,
                });
            };
            bodies.push(body);
        }
        let resolution = if bodies.len() > 1 { Resolution::Merged } else { Resolution::Single };
        return Ok(ResolvedDoc {
            resolution,
            title: display_title,
            body: (!bodies.is_empty()).then(|| crate::drawing::merge(&bodies)),
        });
    }

    // Media bodies are opaque: no line-merge, no synthesized conflict text (you can't merge two
    // images, or inline a webp into JSON). One logical head or keep-both; the bytes are served
    // separately via the binary endpoint. Never run diffy/utf8 over binary.
    if !format.is_mergeable_text() {
        let resolution =
            if doc.logical_heads.len() > 1 { Resolution::Conflict } else { Resolution::Single };
        return Ok(ResolvedDoc { resolution, title: display_title, body: None });
    }

    let [a, b] = match heads.as_slice() {
        [] => {
            return Ok(ResolvedDoc {
                resolution: Resolution::Single,
                title: display_title,
                body: None,
            })
        }
        [only] => {
            return Ok(ResolvedDoc {
                resolution: Resolution::Single,
                title: display_title,
                body: read_body(files, keys, only)
                    .await?
                    .map(|b| String::from_utf8_lossy(&b).into_owned()),
            })
        }
        [a, b] => [*a, *b],
        // Three-plus logical heads. When the whole head set forked from ONE version (three
        // computers changing the same document simultaneously - field-reported when it came
        // back as a wall of whole-document conflict), that version is the base and the N-way
        // alignment merges per-hunk: disjoint edits weave clean, only genuinely disputed
        // regions wear scaffolding, one variant per distinct proposal. Murkier shapes - no
        // single fork point for the set (criss-cross among three-plus), a missing base body
        // - degrade to the whole-document conflict as ever: conservative, lossless.
        many => {
            let mut sides = Vec::new();
            for v in many {
                let Some(body) = read_body(files, keys, v).await? else {
                    return Ok(ResolvedDoc {
                        resolution: Resolution::Conflict,
                        title: display_title,
                        body: None,
                    });
                };
                sides.push((*v, String::from_utf8_lossy(&body).into_owned()));
            }
            let head_hashes: Vec<[u8; 32]> = many.iter().map(|v| v.hash).collect();
            let forks = doc.fork_points_of_heads(&head_hashes);
            let fork_version = match forks.as_slice() {
                [fork] => doc.versions.get(fork),
                _ => None,
            };
            if let Some(fv) = fork_version {
                if let Some(base) = read_body(files, keys, fv).await? {
                    let base = String::from_utf8_lossy(&base).into_owned();
                    let texts: Vec<&str> = sides.iter().map(|(_, t)| t.as_str()).collect();
                    let segments = align_heads(&base, &texts);
                    let disputed = segments.iter().any(|s| matches!(s, Segment::Disputed(_)));
                    // The field-wise title merge, generalized: exactly one head renamed (relative to the fork)
                    // → the rename wins; otherwise the display head's title stands.
                    let renamed: Vec<&&Version> =
                        many.iter().filter(|v| v.header.title != fv.header.title).collect();
                    let title = match renamed.as_slice() {
                        [one] => one.header.title.clone(),
                        _ => display_title,
                    };
                    return Ok(ResolvedDoc {
                        resolution: if disputed {
                            Resolution::Conflict
                        } else {
                            Resolution::Merged
                        },
                        title,
                        body: Some(render_segments(format, &segments, many, names)),
                    });
                }
            }
            return Ok(ResolvedDoc {
                resolution: Resolution::Conflict,
                title: display_title,
                body: Some(whole_version_conflict(format, &sides, names)),
            });
        }
    };

    let (Some(body_a), Some(body_b)) =
        (read_body(files, keys, a).await?, read_body(files, keys, b).await?)
    else {
        return Ok(ResolvedDoc {
            resolution: Resolution::Conflict,
            title: display_title,
            body: None,
        });
    };
    let (text_a, text_b) = (
        String::from_utf8_lossy(&body_a).into_owned(),
        String::from_utf8_lossy(&body_b).into_owned(),
    );

    // The fork point's body is the three-way base. One fork point: use it directly. TWO -
    // the criss-cross case (both sides once resolved the same fork, racing) - synthesize a
    // VIRTUAL base, git-recursive style: merge the two fork points over their own unique
    // common ancestor, clean merges only. (Without this, one raced resolution anywhere in a
    // document's past would degrade every future fork to whole-document conflict, forever -
    // field-found: a well-shaped two-sided edit came back as a wall of markers because the
    // doc carried criss-cross scars from earlier testing.) Anything murkier - zero fork
    // points, three-plus, missing bodies, a conflicted virtual base - degrades to the
    // whole-document conflict as ever: conservative, lossless.
    let base = base_body(files, keys, doc, &a.hash, &b.hash).await?;
    let Some(base) = base else {
        return Ok(ResolvedDoc {
            resolution: Resolution::Conflict,
            title: display_title,
            body: Some(whole_version_conflict(format, &[(a, text_a), (b, text_b)], names)),
        });
    };

    // The field-wise title merge: if exactly one side renamed (relative to the fork point),
    // the rename wins; if both did, the display head's title stands (recoverable - titles
    // never lose words, bodies are the guarantee).
    let fork_title = doc
        .fork_points(&a.hash, &b.hash)
        .first()
        .and_then(|f| doc.versions.get(f))
        .map(|v| v.header.title.clone())
        .unwrap_or_default();
    let title = match (a.header.title != fork_title, b.header.title != fork_title) {
        (true, false) => a.header.title.clone(),
        (false, true) => b.header.title.clone(),
        _ => display_title,
    };

    // The three-way line merge, which is format-agnostic (Marquee source is still lines).
    // Clean = every line from both sides present, nobody asked anything. Overlap presents the
    // conflict per-hunk - inline markers for plaintext, `:::conflict`/`:::variant` vocabulary
    // for Marquee (its markers-are-vocabulary is the whole reason we split the formats).
    //
    // The Marquee presentation is built from merge STRUCTURE (align_heads segments - the same
    // engine the N-way path trusts), never by re-parsing diffy's marked text: a content line
    // that LOOKS like a marker inside a disputed hunk (the user's own "=======", or markers a
    // criss-cross virtual base let surface) is undecidable from the text, and the old line-
    // state-machine translation switched sides at the lookalike, leaving half the conflict in
    // git dialect (field-found 2026-08-01). Plaintext keeps diffy's marked output verbatim -
    // markers ARE its vocabulary, and the same ambiguity is git's own native hazard there.
    match merge_lines(&base, &text_a, &text_b) {
        Ok(merged) => Ok(ResolvedDoc { resolution: Resolution::Merged, title, body: Some(merged) }),
        Err(marked) => Ok(ResolvedDoc {
            resolution: Resolution::Conflict,
            title,
            body: Some(match format {
                Format::Plaintext => marked
                    .replace("<<<<<<< ours", &format!("<<<<<<< {}", side_label(a, names)))
                    .replace(">>>>>>> theirs", &format!(">>>>>>> {}", side_label(b, names))),
                Format::Marquee | Format::Room => {
                    let segments = align_heads(&base, &[text_a.as_str(), text_b.as_str()]);
                    render_segments(format, &segments, &[a, b], names)
                }
                Format::Avif
                | Format::Apng
                | Format::WebmAv1
                | Format::OggOpus
                | Format::Book
                | Format::Mixtape
                | Format::Drawing => {
                    unreachable!("media and drawings never reach text merge")
                }
            }),
        }),
    }
}

/// Three-way line merge with git's plain ours/theirs conflict style (no `||||||| original`
/// base section). One function so every merge in the resolver agrees - and the style choice
/// is load-bearing: the recursive virtual base may itself carry conflict markers, and diff3's
/// base section was the channel they leaked through into user-facing output (found as a
/// hash-order-dependent test flake; the leak is structurally closed with the base section
/// gone, since the SIDES are always real user text).
fn merge_lines(base: &str, a: &str, b: &str) -> Result<String, String> {
    diffy::MergeOptions::new().set_conflict_style(diffy::ConflictStyle::Merge).merge(base, a, b)
}

/// The three-way base for a pair of heads, as text - git's recursive strategy, bounded. One
/// fork point reads directly. Two (the criss-cross: a raced resolution somewhere in history)
/// recurse: synthesize THEIR base the same way, merge them over it - and, exactly as git's
/// recursive strategy does, a CONFLICTED virtual merge still serves as the base, markers and
/// all: the sides being merged over it almost always agree about the once-resolved region
/// (they both descend from its resolution), so the marker lines cancel against both sides
/// and never reach the output; where they genuinely don't cancel, they surface inside a
/// conflict hunk, which is honest. Depth-limited (nested criss-crosses converge in one or two
/// levels or aren't worth chasing); everything murkier - zero fork points, three-plus,
/// missing bodies, a conflicted virtual - is `None`, and the caller degrades to the
/// whole-document conflict: conservative, lossless.
fn base_body<'a>(
    files: &'a FileStore,
    keys: &'a EpochKeys,
    doc: &'a Doc,
    a: &'a [u8; 32],
    b: &'a [u8; 32],
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<String>, AppError>> + Send + 'a>,
> {
    fn depth_limited<'a>(
        files: &'a FileStore,
        keys: &'a EpochKeys,
        doc: &'a Doc,
        a: [u8; 32],
        b: [u8; 32],
        depth: u8,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<String>, AppError>> + Send + 'a>,
    > {
        Box::pin(async move {
            if depth > 4 {
                return Ok(None);
            }
            let read_text = |hash: [u8; 32]| async move {
                match doc.versions.get(&hash) {
                    Some(v) => Ok::<_, AppError>(
                        read_body(files, keys, v)
                            .await?
                            .map(|b| String::from_utf8_lossy(&b).into_owned()),
                    ),
                    None => Ok(None),
                }
            };
            match doc.fork_points(&a, &b).as_slice() {
                [one] => read_text(*one).await,
                [f1, f2] => {
                    let sub = depth_limited(files, keys, doc, *f1, *f2, depth + 1).await?;
                    let (Some(sub), Some(b1), Some(b2)) =
                        (sub, read_text(*f1).await?, read_text(*f2).await?)
                    else {
                        return Ok(None);
                    };
                    Ok(Some(match merge_lines(&sub, &b1, &b2) {
                        Ok(clean) => clean,
                        Err(markered) => markered, // git-style: a conflicted base still bases
                    }))
                }
                _ => Ok(None),
            }
        })
    }
    depth_limited(files, keys, doc, *a, *b, 0)
}

/// Read and decrypt one version's body from the file layer.
pub async fn read_body(
    files: &FileStore,
    keys: &EpochKeys,
    version: &Version,
) -> Result<Option<Vec<u8>>, AppError> {
    let hash = iroh_blobs::Hash::from_bytes(version.header.file_hash);
    files.get_decrypted(hash, keys).await.map_err(AppError::Internal)
}

#[cfg(test)]
mod tests {

    /// The implicit tags' rule: a picture is an image, a silent loop is too however it's stored,
    /// a film is a video, a sound is audio, and words are none; a note names them in one order.
    #[test]
    fn media_is_tagged_by_what_it_is() {
        use super::{implicit_of, media_tag, Format};
        assert_eq!(media_tag(Format::Avif.to_wire(), false), Some("image"));
        assert_eq!(media_tag(Format::Apng.to_wire(), true), Some("image"));
        assert_eq!(media_tag(Format::WebmAv1.to_wire(), true), Some("image"));
        assert_eq!(media_tag(Format::WebmAv1.to_wire(), false), Some("video"));
        assert_eq!(media_tag(Format::OggOpus.to_wire(), false), Some("audio"));
        assert_eq!(media_tag(Format::Marquee.to_wire(), false), None);
        assert_eq!(media_tag(Format::Drawing.to_wire(), false), None);
        assert_eq!(
            implicit_of(&[], [Some("audio"), None, Some("image"), Some("image")].into_iter()),
            vec!["image", "audio"]
        );
        assert_eq!(
            implicit_of(&[Some("short")], [Some("image")].into_iter()),
            vec!["image", "short"]
        );
    }

    /// The length tags' bounds (Curtis, 2026-10-01): under 75 micro, 75 to 500 short, 500 to 2,000
    /// medium, 2,000 and past long - and an empty note none.
    #[test]
    fn words_are_tagged_by_how_many() {
        use super::{length_tag, word_count};
        assert_eq!(length_tag(0), None);
        assert_eq!(length_tag(1), Some("micro"));
        assert_eq!(length_tag(74), Some("micro"));
        assert_eq!(length_tag(75), Some("short"));
        assert_eq!(length_tag(499), Some("short"));
        assert_eq!(length_tag(500), Some("medium"));
        assert_eq!(length_tag(1999), Some("medium"));
        assert_eq!(length_tag(2000), Some("long"));
        assert_eq!(word_count("two words - and   a link https://x.y/z !"), 6);
    }

    /// PUBLISH.md: a date-time claim is the author's local wall-clock; a bare date is that
    /// day at the publication's own local time-of-day; anything else is no claim.
    #[test]
    fn a_claimed_date_is_local_and_a_bare_day_takes_the_publish_hour() {
        const MAY_4: i64 = 1_556_928_000_000; // 2019-05-04T00:00Z
                                              // Publishing at 20:00 local in UTC-7 (offset +420): a bare day lands at 20:00 local
                                              // on that day = 03:00Z the next morning.
        let now = MAY_4 + 30 * 86_400_000 + (20 * 3_600 + 7 * 3_600) * 1_000;
        assert_eq!(super::claimed_ms("2019-05-04", now, 420), Some(MAY_4 + 27 * 3_600_000));
        // In UTC, a bare day is that day at the current UTC time-of-day.
        assert_eq!(super::claimed_ms("2019-05-04", MAY_4 + 5_000_000, 0), Some(MAY_4 + 5_000_000));
        // A date-time claim is local wall-clock, shifted to UTC by the offset.
        assert_eq!(
            super::claimed_ms("2019-05-04T15:35", now, 420),
            Some(1_556_984_100_000 + 420 * 60_000)
        );
        assert_eq!(super::claimed_ms("2019-05-04T15:35", now, 0), Some(1_556_984_100_000));
        assert_eq!(super::claimed_ms("2019-13-01", now, 0), None);
        assert_eq!(super::claimed_ms("yesterday", now, 0), None);
        assert_eq!(super::claimed_ms("", now, 0), None);
    }
    /// Append a public doc header straight to the POSTS chain. The real publish path needs a
    /// FileStore for the body; the fold under test only reads the header, so this stays a unit
    /// test instead of an integration one.
    async fn mint_public_header(
        db: &Db,
        key: &ringtome_proto::SigningKey,
        doc_id: &[u8; 16],
        title: &str,
    ) {
        mint_public_part(db, key, doc_id, title, None).await
    }

    /// [`mint_public_header`], as a page of a book when `part_of` names one.
    async fn mint_public_part(
        db: &Db,
        key: &ringtome_proto::SigningKey,
        doc_id: &[u8; 16],
        title: &str,
        part_of: Option<[u8; 16]>,
    ) {
        let header = DocHeaderPlain {
            im: false,
            dated_ms: None,
            animation: false,
            part_of,
            trusted_only: false,
            settled: false,
            doc_id: *doc_id,
            parents: Vec::new(),
            file_hash: [1u8; 32],
            body_hash: [1u8; 32],
            title: title.to_string(),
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
        crate::record::imaol::append(
            db,
            key,
            service::POSTS,
            entry_type::DOC_HEADER,
            Payload::Inline(header.encode().unwrap()),
        )
        .await
        .unwrap();
    }

    /// The gap this whole slice exists to close: before the public tombstone, a deleted post
    /// stayed on the shelf forever from every other node's point of view, because the only
    /// record of the deletion was an epoch-encrypted fact on a private chain.
    #[tokio::test]
    async fn a_public_retraction_takes_a_document_off_the_shelf() {
        let db = crate::db::test_user_db().await;
        let key = ringtome_proto::SigningKey::from_bytes(&[7u8; 32]);

        let doc = [3u8; 16];
        mint_public_header(&db, &key, &doc, "a post worth regretting").await;
        assert!(
            public_doc_ids(&db).await.unwrap().contains(&hex::encode(doc)),
            "precondition: it is on the shelf"
        );

        retract_public(&db, &key, &doc).await.unwrap();
        assert!(
            !public_doc_ids(&db).await.unwrap().contains(&hex::encode(doc)),
            "a withdrawn document leaves the shelf - which is what fanout::retract_vanished \
             reconciles every reader's journal against"
        );
    }

    /// A book's pages are left out of the posts shelf in SQL, so a page of posts is full however
    /// many pages sit above them (Curtis, 2026-10-15: a 20-page book left a profile six posts and
    /// no "more").
    #[tokio::test]
    async fn a_books_pages_never_short_a_page_of_posts() {
        let db = crate::db::test_user_db().await;
        let key = ringtome_proto::SigningKey::from_bytes(&[10u8; 32]);
        for n in 0..3u8 {
            mint_public_header(&db, &key, &[100 + n; 16], &format!("post {n}")).await;
        }
        let book = [50u8; 16];
        mint_public_header(&db, &key, &book, "the book").await;
        for n in 0..10u8 {
            mint_public_part(&db, &key, &[n; 16], &format!("page {n}"), Some(book)).await;
        }

        let docs = public_docs(&db, None, 4).await.unwrap();
        assert!(docs.iter().all(|p| p.part_of.is_some()), "precondition: the pages are newest");

        let posts = public_posts(&db, None, 3).await.unwrap();
        assert_eq!(posts.len(), 3, "a full page, the pages above it skipped");
        assert!(posts.iter().all(|p| p.part_of.is_none()));
        let last = posts.last().unwrap();
        let rest = public_posts(&db, Some((last.display_ms(), last.doc_id)), 3).await.unwrap();
        assert_eq!(posts.len() + rest.len(), 4, "the book and its three posts, and nothing else");
        assert!(rest.iter().all(|p| p.part_of.is_none()));
    }

    /// Order-independence, which finality buys: a node that folds the tombstone before the
    /// header it withdraws must settle the same as one that folds them the other way round.
    #[tokio::test]
    async fn a_retraction_that_arrives_first_still_wins() {
        let db = crate::db::test_user_db().await;
        let key = ringtome_proto::SigningKey::from_bytes(&[8u8; 32]);
        let doc = [4u8; 16];

        // The tombstone is minted first, then the header - the out-of-order arrival, which is
        // ordinary on a network where entries stream in whatever order a peer had them.
        retract_public(&db, &key, &doc).await.unwrap();
        mint_public_header(&db, &key, &doc, "posted after the tombstone").await;

        assert!(
            !public_doc_ids(&db).await.unwrap().contains(&hex::encode(doc)),
            "a tombstone is final for its document id, whichever order the fold saw them in"
        );
    }

    /// Both public entry types share one chain and therefore one watermark. If the fold ever
    /// advanced past one type while reading only the other, entries would be skipped in
    /// silence - so: interleave them and check nothing is lost.
    #[tokio::test]
    async fn headers_and_tombstones_interleave_without_losing_either() {
        let db = crate::db::test_user_db().await;
        let key = ringtome_proto::SigningKey::from_bytes(&[9u8; 32]);
        let (kept, withdrawn) = ([5u8; 16], [6u8; 16]);

        mint_public_header(&db, &key, &kept, "stays").await;
        retract_public(&db, &key, &withdrawn).await.unwrap();
        mint_public_header(&db, &key, &withdrawn, "goes").await;
        retract_public(&db, &key, &kept).await.unwrap();
        mint_public_header(&db, &key, &kept, "stays, edited").await;

        let shelf = public_doc_ids(&db).await.unwrap();
        assert!(!shelf.contains(&hex::encode(withdrawn)), "the withdrawn document is gone");
        assert!(
            !shelf.contains(&hex::encode(kept)),
            "and so is the other one - both tombstones folded, neither skipped by the shared \
             watermark"
        );
    }

    use super::*;

    async fn test_db() -> Db {
        crate::db::test_user_db().await
    }

    fn signer(byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[byte; 32])
    }

    // The two save helpers below take the `Save` struct's fields positionally on purpose:
    // being a terse shorthand for a struct literal IS their job, at ~40 call sites, and
    // giving them a struct parameter would just restore the thing they exist to avoid. The
    // arity lint is right about production signatures and wrong about this.
    #[allow(clippy::too_many_arguments)]
    async fn save(
        db: &Db,
        key: &SigningKey,
        keys: &EpochKeys,
        files: &FileStore,
        doc_id: [u8; 16],
        parents: Vec<[u8; 32]>,
        title: &str,
        body: &[u8],
    ) -> [u8; 32] {
        save_version(
            db,
            key,
            keys,
            files,
            Save {
                doc_id,
                parents,
                title: title.into(),
                body: body.into(),
                format: Format::Plaintext,
                media: None,
                refs: Vec::new(),
            },
        )
        .await
        .unwrap()
    }

    /// Save helper that lets a test pick the format (for the Marquee conflict tests).
    #[allow(clippy::too_many_arguments)]
    async fn save_fmt(
        db: &Db,
        key: &SigningKey,
        keys: &EpochKeys,
        files: &FileStore,
        doc_id: [u8; 16],
        parents: Vec<[u8; 32]>,
        title: &str,
        body: &[u8],
        format: Format,
    ) -> [u8; 32] {
        save_version(
            db,
            key,
            keys,
            files,
            Save {
                doc_id,
                parents,
                title: title.into(),
                body: body.into(),
                format,
                media: None,
                refs: Vec::new(),
            },
        )
        .await
        .unwrap()
    }

    /// The file layer's version of `file_hash` of a document's display head.
    async fn head_file(db: &Db, keys: &EpochKeys, doc_id: &[u8; 16]) -> [u8; 32] {
        let view = materialize(db, keys).await.unwrap();
        view.docs.get(doc_id).unwrap().display_head().unwrap().header.file_hash
    }

    /// A media document as ingest leaves it: its body, and a thumbnail named by hash and print.
    async fn save_media(
        db: &Db,
        key: &SigningKey,
        keys: &EpochKeys,
        files: &FileStore,
        doc_id: [u8; 16],
        format: Format,
        thumb: [u8; 32],
    ) {
        save_version(
            db,
            key,
            keys,
            files,
            Save {
                doc_id,
                parents: vec![],
                title: "media".into(),
                body: doc_id.to_vec(),
                format,
                media: Some(MediaMeta {
                    width: None,
                    height: None,
                    duration_ms: Some(1_000),
                    thumb_hash: Some(thumb),
                    preview_hash: None,
                    animation: false,
                    thumb_print: Some(thumb),
                    source_print: None,
                }),
                refs: Vec::new(),
            },
        )
        .await
        .unwrap();
    }

    async fn head_thumb(db: &Db, keys: &EpochKeys, doc_id: &[u8; 16]) -> Option<[u8; 32]> {
        let view = materialize(db, keys).await.unwrap();
        view.docs.get(doc_id).unwrap().display_head().unwrap().header.thumb_hash
    }

    /// A media document's thumbnail is chosen (2026-10-11) as a new version that changes nothing
    /// else: a picture's own thumbnail is named, blob and print, and reset goes back to the one the
    /// document was made with. Text has no thumbnail to choose.
    #[tokio::test]
    async fn a_thumbnail_is_chosen_lent_and_reset() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let (sound, picture, note) = (new_doc_id(), new_doc_id(), new_doc_id());
        save_media(&db, &key, &keys, &files, sound, Format::OggOpus, [1u8; 32]).await;
        save_media(&db, &key, &keys, &files, picture, Format::Avif, [2u8; 32]).await;
        save(&db, &key, &keys, &files, note, vec![], "note", b"words").await;

        let (hash, print) = private_thumb_of(&db, &keys, picture).await.unwrap().unwrap();
        assert_eq!((hash, print), ([2u8; 32], Some([2u8; 32])), "the picture lends its own");
        rethumb(&db, &key, &keys, sound, Some(hash), print).await.unwrap();
        assert_eq!(head_thumb(&db, &keys, &sound).await, Some([2u8; 32]));
        let view = materialize(&db, &keys).await.unwrap();
        let head = view.docs.get(&sound).unwrap().display_head().unwrap().clone();
        assert_eq!(head.header.duration_ms, Some(1_000), "nothing else changed");
        assert_eq!(head.header.title, "media");
        assert_eq!(head_prints(&db, &head.hash).await.unwrap().thumb, Some([2u8; 32]));

        let (born, born_print) = born_thumb(&db, &keys, sound).await.unwrap();
        assert_eq!((born, born_print), (Some([1u8; 32]), Some([1u8; 32])));
        rethumb(&db, &key, &keys, sound, born, born_print).await.unwrap();
        assert_eq!(head_thumb(&db, &keys, &sound).await, Some([1u8; 32]), "back to its own");

        let refused = rethumb(&db, &key, &keys, note, Some(hash), print).await;
        assert!(matches!(refused, Err(AppError::BadRequest(_))), "text has no thumbnail");
    }

    /// Private dedup (plans/DEDUP.md): the same bytes saved into two documents are ONE blob - the
    /// second names the first's ciphertext, found by the body's content print - and each document
    /// reads its words back. The print is in the header and the row.
    #[tokio::test]
    async fn the_same_body_in_two_documents_is_one_blob() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let (a, b) = (new_doc_id(), new_doc_id());
        save(&db, &key, &keys, &files, a, vec![], "first", b"the surprised pikachu").await;
        save(&db, &key, &keys, &files, b, vec![], "second", b"the surprised pikachu").await;
        let (fa, fb) = (head_file(&db, &keys, &a).await, head_file(&db, &keys, &b).await);
        assert_eq!(fa, fb, "the second document names the first's blob");
        let view = materialize(&db, &keys).await.unwrap();
        let head = view.docs.get(&b).unwrap().display_head().unwrap();
        assert_eq!(
            read_body(&files, &keys, head).await.unwrap().unwrap(),
            b"the surprised pikachu"
        );
        let printed: Vec<(Option<Vec<u8>>,)> =
            db.fetch_all("SELECT body_print FROM doc_versions", ()).await.unwrap();
        let expect = content_print(&keys.print_key().unwrap(), b"the surprised pikachu");
        assert!(printed.iter().all(|(p,)| p.as_deref() == Some(expect.as_slice())));
        // Different bytes are a different blob.
        let c = new_doc_id();
        save(&db, &key, &keys, &files, c, vec![], "third", b"a different meme").await;
        assert_ne!(head_file(&db, &keys, &c).await, fa);
    }

    /// A key rotation doesn't split dedup (plans/DEDUP.md, ruling 3): the print key is epoch 0's,
    /// so after a rotation the same bytes still find the blob stored under the old epoch, and a
    /// reader holding every epoch reads it.
    #[tokio::test]
    async fn a_rotation_still_finds_the_old_blob() {
        let db = test_db().await;
        let key = signer(1);
        let before = EpochKeys::single(0, [5u8; 32]);
        let after = EpochKeys::of(&[(0, [5u8; 32]), (1, [6u8; 32])]);
        let files = FileStore::memory();
        let (a, b) = (new_doc_id(), new_doc_id());
        save(&db, &key, &before, &files, a, vec![], "old", b"the album cover").await;
        save(&db, &key, &after, &files, b, vec![], "new", b"the album cover").await;
        assert_eq!(head_file(&db, &after, &a).await, head_file(&db, &after, &b).await);
        let view = materialize(&db, &after).await.unwrap();
        let head = view.docs.get(&b).unwrap().display_head().unwrap();
        assert_eq!(read_body(&files, &after, head).await.unwrap().unwrap(), b"the album cover");
    }

    /// A print that names a blob this node doesn't hold - another device's, not fetched yet - is
    /// a miss: the save stores its own copy rather than name bytes it can't serve.
    #[tokio::test]
    async fn a_print_whose_blob_is_not_here_is_a_miss() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let (here, elsewhere) = (FileStore::memory(), FileStore::memory());
        let (a, b) = (new_doc_id(), new_doc_id());
        save(&db, &key, &keys, &elsewhere, a, vec![], "theirs", b"same bytes").await;
        save(&db, &key, &keys, &here, b, vec![], "ours", b"same bytes").await;
        let fb = head_file(&db, &keys, &b).await;
        assert_ne!(head_file(&db, &keys, &a).await, fb, "a fresh blob, not one this node lacks");
        assert!(here.has(iroh_blobs::Hash::from_bytes(fb)).await);
    }

    /// The public lane keeps no prints (plans/DEDUP.md, ruling 2): even a header that carried one
    /// folds with none, so no public row can answer "does this persona hold that file?".
    #[test]
    fn prints_are_the_private_lanes_alone() {
        assert_eq!(private_print("private", Some([1u8; 32])), Some(vec![1u8; 32]));
        assert_eq!(private_print("public", Some([1u8; 32])), None);
        assert_eq!(private_print("private", None), None);
    }

    #[tokio::test]
    async fn save_materialize_read_round_trip() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "shopping", b"eggs").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.heads, vec![v1]);
        assert!(!doc.diverged());

        let head = doc.display_head().unwrap();
        assert_eq!(head.header.title, "shopping");
        let body = read_body(&files, &keys, head).await.unwrap();
        assert_eq!(body.unwrap(), b"eggs");
    }

    /// The swap's correctness claim, pinned (2026-08-10): reading ONE document must give the
    /// same DAG the whole-corpus materializer would have handed back for it. Save and retitle
    /// took the corpus path until this test existed to make the narrow path's equivalence
    /// checkable, so any future divergence between the two resolvers fails here rather than
    /// silently changing what a save is parented on.
    #[tokio::test]
    async fn one_document_loads_exactly_what_the_whole_view_would_hold() {
        let db = test_db().await;
        let key = signer(1);
        let other = signer(2);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        // Two documents, so "the corpus" is genuinely bigger than "this document" - and the
        // one under test is diverged across two devices, which is where the resolver does its
        // interesting work (twins, echoes, logical heads).
        let quiet = new_doc_id();
        save(&db, &key, &keys, &files, quiet, vec![], "quiet", b"unrelated").await;

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"one").await;
        let a = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"one two").await;
        let b = save(&db, &other, &keys, &files, doc_id, vec![v1], "t", b"one three").await;

        let view = materialize(&db, &keys).await.unwrap();
        let from_view = view.docs.get(&doc_id).unwrap();
        let alone = load_doc(&db, &doc_id).await.unwrap();

        assert!(from_view.diverged(), "the fixture actually forks");
        assert_eq!(alone.lane, from_view.lane);
        assert_eq!(
            alone.versions.keys().collect::<Vec<_>>(),
            from_view.versions.keys().collect::<Vec<_>>(),
            "same versions"
        );
        let mut mine = alone.heads.clone();
        let mut theirs = from_view.heads.clone();
        mine.sort();
        theirs.sort();
        assert_eq!(mine, theirs, "same DAG heads");
        assert_eq!(
            alone.logical_heads, from_view.logical_heads,
            "same logical heads - what a retitle parents on"
        );
        assert_eq!(
            alone.display_head().map(|v| v.hash),
            from_view.display_head().map(|v| v.hash),
            "same display head"
        );
        assert!(alone.heads.contains(&a) && alone.heads.contains(&b));

        // And a document nobody has written loads EMPTY rather than erroring - the shape the
        // genesis save relies on now that it no longer asks the corpus.
        let unknown = load_doc(&db, &new_doc_id()).await.unwrap();
        assert!(unknown.versions.is_empty());
        assert!(unknown.display_head().is_none());
    }

    #[tokio::test]
    async fn fast_forward_saves_keep_one_head() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"one").await;
        let v2 = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"one two").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.heads, vec![v2]);
        assert_eq!(doc.versions.len(), 2);
        assert!(!doc.diverged());
    }

    /// NOTES_APP's acceptance scenario: a stale tab saves old text after another device moved
    /// the head. Whole-note LWW would silently destroy the newer words; the DAG keeps both.
    #[tokio::test]
    async fn stale_tab_divergence_keeps_both_versions() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "draft", b"start").await;
        // The PC afternoon: a real continuation.
        let pc = save(
            &db,
            &key,
            &keys,
            &files,
            doc_id,
            vec![v1],
            "draft",
            b"start, then a whole afternoon",
        )
        .await;
        // The stale phone tab: same parent, older text, NEWER wall-clock claim.
        let phone = save(&db, &key, &keys, &files, doc_id, vec![v1], "draft", b"start!").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();

        assert!(doc.diverged(), "two saves sharing a parent must be detected");
        let mut heads = doc.heads.clone();
        heads.sort();
        let mut expect = vec![pc, phone];
        expect.sort();
        assert_eq!(heads, expect, "both siblings survive as heads");

        // Never-lose: BOTH bodies remain readable, whatever the display order says.
        for h in &doc.heads {
            let v = doc.versions.get(h).unwrap();
            assert!(read_body(&files, &keys, v).await.unwrap().is_some());
        }
    }

    /// Rung 30 (the true head set): a database on 29 with a document's memo row climbs, keeps the
    /// row, and leaves its true heads NULL - "not memoized yet", which sends that document's
    /// editor load the whole way until its next change fills it.
    #[tokio::test]
    async fn rung_30_keeps_the_memo_and_leaves_the_true_heads_unknown() {
        let db = crate::db::test_memory_db().await;
        let at_29 = crate::migrations::USER.iter().position(|r| r.version == 30).unwrap();
        crate::migrations::climb(&db, &crate::migrations::USER[..at_29], "user").await.unwrap();
        db.execute(
            "INSERT INTO doc_heads (doc_id, entry_hash, title, file_hash, logical_heads, diverged,
                                    genesis_ms, head_ms, heads_fp, head_bodies)
             VALUES (x'01', x'02', 'kept', x'03', 1, 0, 1, 1, x'04', x'05')",
            (),
        )
        .await
        .unwrap();
        crate::migrations::climb(&db, crate::migrations::USER, "user").await.unwrap();
        let (title, true_heads): (String, Option<Vec<u8>>) =
            db.fetch_one("SELECT title, true_heads FROM doc_heads", ()).await.unwrap();
        assert_eq!(title, "kept");
        assert_eq!(true_heads, None);
    }

    /// The save fast-forward writes exactly the row the whole-history rebuild would (2026-10-03):
    /// every column, after every step - a chain of saves (fast), two devices saving the same words
    /// (the second takes the whole way), the save that heals them (fast again, on two true heads),
    /// and a real fork and its merge (the whole way: the memo shows two logical heads). The
    /// thread's counter proves which path wrote each row.
    #[tokio::test]
    async fn the_save_fast_forward_writes_what_the_whole_rebuild_would() {
        let db = test_db().await;
        let (one, two) = (signer(1), signer(2));
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let doc_id = new_doc_id();
        let row = |db: Db| async move {
            let (_, rows) = db
                .query_drained("SELECT * FROM doc_heads WHERE doc_id = ?1", (doc_id.to_vec(),))
                .await
                .unwrap();
            format!("{rows:?}")
        };
        // Save, then: the row as written, and the row the whole rebuild writes, must be one.
        let fast = || FAST_FORWARDS.with(|n| n.get());
        // A save's version is folded by the NEXT catch-up (the one the next save or read runs), so
        // fold it here first - otherwise this compares the row from before the save.
        let check = |db: Db, label: &'static str| async move {
            catch_up(&db, &EpochKeys::single(0, [5u8; 32])).await.unwrap();
            let written = row(db.clone()).await;
            refresh_doc_heads(&db, &BTreeSet::from([doc_id]), &BTreeMap::new()).await.unwrap();
            assert_eq!(written, row(db).await, "{label}: the fast row and the whole row differ");
        };

        let mut head = save(&db, &one, &keys, &files, doc_id, vec![], "t", b"v0").await;
        check(db.clone(), "genesis").await;
        let before = fast();
        for i in 1..6 {
            head =
                save(&db, &one, &keys, &files, doc_id, vec![head], "t", format!("v{i}").as_bytes())
                    .await;
            check(db.clone(), "a chain save").await;
        }
        assert_eq!(fast() - before, 5, "every chain save took the fast path");

        let base = head;
        let t1 = save(&db, &one, &keys, &files, doc_id, vec![base], "t", b"twin words").await;
        check(db.clone(), "the first twin").await;
        let before = fast();
        let t2 = save(&db, &two, &keys, &files, doc_id, vec![base], "t", b"twin words").await;
        check(db.clone(), "the second twin").await;
        assert_eq!(
            fast(),
            before,
            "a twin is not a fast-forward - its parent isn't the true heads"
        );

        let before = fast();
        let healed = save(&db, &one, &keys, &files, doc_id, vec![t1, t2], "t", b"healed").await;
        check(db.clone(), "the healing save").await;
        assert_eq!(fast() - before, 1, "saving on both twins IS a fast-forward");

        let f1 = save(&db, &one, &keys, &files, doc_id, vec![healed], "t", b"one way").await;
        check(db.clone(), "a fork's first side").await;
        let before = fast();
        let f2 = save(&db, &two, &keys, &files, doc_id, vec![healed], "t", b"another way").await;
        check(db.clone(), "a fork's second side").await;
        save(&db, &one, &keys, &files, doc_id, vec![f1, f2], "t", b"merged").await;
        check(db.clone(), "the merge").await;
        assert_eq!(
            fast(),
            before,
            "a real fork shows two logical heads, so it and the merge that ends it take the whole way"
        );
    }

    /// The editor's load without the history (`materialize_current`, 2026-10-03) answers exactly
    /// what the whole document does - display head, logical heads, the TRUE heads a save must
    /// parent on, lane, and the resolved title and words - for a plain chain and for two devices
    /// that saved the same words (two true heads, one logical); and declines a real divergence.
    #[tokio::test]
    async fn the_current_head_alone_answers_as_the_whole_document_does() {
        let db = test_db().await;
        let (one, two) = (signer(1), signer(2));
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        async fn same(
            db: &Db,
            keys: &EpochKeys,
            files: &FileStore,
            doc_id: [u8; 16],
        ) -> Option<usize> {
            let current = materialize_current(db, keys, &doc_id).await.unwrap()?;
            let whole = materialize_one(db, keys, &doc_id).await.unwrap().unwrap();
            let mut a = current.heads.clone();
            a.sort();
            let mut b = whole.heads.clone();
            b.sort();
            assert_eq!(a, b, "the true heads a save parents on");
            assert_eq!(current.logical_heads, whole.logical_heads);
            assert_eq!(current.lane, whole.lane);
            assert_eq!(
                current.display_head().map(|v| v.hash),
                whole.display_head().map(|v| v.hash)
            );
            let names = BTreeMap::new();
            let r1 = resolve(files, keys, &current, &names).await.unwrap();
            let r2 = resolve(files, keys, &whole, &names).await.unwrap();
            assert_eq!((r1.title, r1.body), (r2.title, r2.body));
            Some(whole.heads.len())
        }

        // A plain chain, saved many times.
        let chain = new_doc_id();
        let mut head = save(&db, &one, &keys, &files, chain, vec![], "t", b"v0").await;
        for i in 1..20 {
            head =
                save(&db, &one, &keys, &files, chain, vec![head], "t", format!("v{i}").as_bytes())
                    .await;
        }
        assert_eq!(
            same(&db, &keys, &files, chain).await,
            Some(1),
            "a chain: one true head, answered alike"
        );

        // Two devices saving the same words on the same parent: two true heads, one logical.
        let twins = new_doc_id();
        let base = save(&db, &one, &keys, &files, twins, vec![], "t", b"base").await;
        save(&db, &one, &keys, &files, twins, vec![base], "t", b"the same words").await;
        save(&db, &two, &keys, &files, twins, vec![base], "t", b"the same words").await;
        assert_eq!(
            same(&db, &keys, &files, twins).await,
            Some(2),
            "folded twins: BOTH true heads come back for the next save to parent on"
        );

        // A real divergence: the history is needed, and the shortcut declines.
        let forked = new_doc_id();
        let root = save(&db, &one, &keys, &files, forked, vec![], "t", b"base").await;
        save(&db, &one, &keys, &files, forked, vec![root], "t", b"one way").await;
        save(&db, &two, &keys, &files, forked, vec![root], "t", b"another way").await;
        assert!(materialize_current(&db, &keys, &forked).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn no_op_saves_bounce_but_reverts_do_not() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"start").await;

        // Identical content + title against the same parent: bounced - the parent's own hash
        // comes back and the chain does not grow.
        let bounced = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start").await;
        assert_eq!(bounced, v1);
        let view = materialize(&db, &keys).await.unwrap();
        assert_eq!(view.docs.get(&doc_id).unwrap().versions.len(), 1);

        // A title-only change is a real save.
        let renamed = save(&db, &key, &keys, &files, doc_id, vec![v1], "t2", b"start").await;
        assert_ne!(renamed, v1);

        // Edit, then revert to the ORIGINAL content: parent is the edit, so this is a real
        // event, not a no-op - the revert must be written (content matches the grandparent,
        // never the parent).
        let edited =
            save(&db, &key, &keys, &files, doc_id, vec![renamed], "t2", b"start, oops").await;
        let reverted = save(&db, &key, &keys, &files, doc_id, vec![edited], "t2", b"start").await;
        assert_ne!(reverted, edited);
        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.versions.len(), 4);
        assert_eq!(doc.heads, vec![reverted]);

        // And the revert REUSED the original blob: same content, same file - a fresh encrypt
        // would necessarily differ (random nonce), so hash equality proves no new blob.
        assert_eq!(
            doc.versions.get(&reverted).unwrap().header.file_hash,
            doc.versions.get(&v1).unwrap().header.file_hash,
        );

        // A FORMAT-only change is a real save too: conversion (plaintext → marquee, same
        // bytes, same title) is the explicit act the format doctrine promises, and a bounce
        // that ignored format would swallow it silently. (Caught in review before the editor
        // shipped its convert control.)
        let convert = |parents: Vec<[u8; 32]>| Save {
            doc_id,
            parents,
            title: "t2".into(),
            body: b"start".to_vec(),
            format: Format::Marquee,
            media: None,
            refs: Vec::new(),
        };
        let converted =
            save_version(&db, &key, &keys, &files, convert(vec![reverted])).await.unwrap();
        assert_ne!(converted, reverted, "conversion must not bounce");
        // And saving again in the SAME format bounces as ever.
        let bounced_again =
            save_version(&db, &key, &keys, &files, convert(vec![converted])).await.unwrap();
        assert_eq!(bounced_again, converted);
    }

    /// Notes are private: their entries AND their frontiers stay behind the member proof. A
    /// stranger syncing public chains must see no evidence the notes chain exists.
    #[tokio::test]
    async fn notes_chains_are_withheld_from_unproven_peers() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        save(&db, &key, &keys, &files, doc_id, vec![], "secret", b"words").await;

        let public = crate::net::sync::local_frontiers(&db, false).await.unwrap();
        assert!(
            !public
                .iter()
                .any(|f| f.service == ringtome_proto::registry::service::DOCUMENTS_PRIVATE),
            "notes frontiers must not be offered to unproven peers"
        );
        let member = crate::net::sync::local_frontiers(&db, true).await.unwrap();
        assert!(member
            .iter()
            .any(|f| f.service == ringtome_proto::registry::service::DOCUMENTS_PRIVATE));
    }

    /// The twin collapse: the same fix made on two devices before they synced. Two DAG heads, identical
    /// words - not a decision anyone should be asked to make.
    #[tokio::test]
    async fn identical_twins_collapse_to_one_logical_head() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"start").await;
        // Both "devices" apply the same edit from the same parent (each dodges the bounce:
        // the content differs from v1).
        let a = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, fixed").await;
        let b = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, fixed").await;
        assert_ne!(a, b, "distinct saves, distinct versions");

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.heads.len(), 2, "the DAG truthfully holds both");
        assert_eq!(doc.logical_heads.len(), 1, "the words diverged zero ways");
        assert!(!doc.diverged());
    }

    /// The echo fold: edit-then-revert on one side while the other side wrote something real. The
    /// revert equals the fork point, contributed nothing, and folds - diff3's degenerate case.
    #[tokio::test]
    async fn ancestor_echo_folds_away() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"start").await;
        let pc = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, then an afternoon")
            .await;
        // The phone: a real edit, then a revert back to the fork point's exact content.
        let typo = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, typo").await;
        let revert = save(&db, &key, &keys, &files, doc_id, vec![typo], "t", b"start").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        let mut dag_heads = doc.heads.clone();
        dag_heads.sort();
        let mut expect = vec![pc, revert];
        expect.sort();
        assert_eq!(dag_heads, expect, "the DAG truthfully holds both");
        assert_eq!(doc.logical_heads, vec![pc], "the echo folds; the afternoon stands");
        assert!(!doc.diverged());
    }

    /// A revert to a DEEPER ancestor than the fork point is a real choice: relative to the
    /// fork, both sides changed something. Stays diverged - keep-both never loses words.
    #[tokio::test]
    async fn revert_past_the_fork_point_stays_diverged() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v0 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"draft one").await;
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![v0], "t", b"draft two").await;
        // Fork at v1: one side writes on; the other reverts all the way to v0's content.
        let _on = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"draft three").await;
        let _back = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"draft one").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.logical_heads.len(), 2, "both sides changed the fork's content");
        assert!(doc.diverged());
    }

    /// A rename is real content: body echoing the fork point does NOT fold when the title
    /// changed: a rename is content, and combining it with an independent body edit is the
    /// field-wise merge's decision, never the read-time folding's.
    #[tokio::test]
    async fn title_change_never_folds() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"start").await;
        let _pc = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, more").await;
        let typo = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, typo").await;
        let _renamed_revert =
            save(&db, &key, &keys, &files, doc_id, vec![typo], "better title", b"start").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.logical_heads.len(), 2, "the rename survives as its own head");
        assert!(doc.diverged());
    }

    async fn resolve_doc(
        db: &Db,
        keys: &EpochKeys,
        files: &FileStore,
        doc_id: &[u8; 16],
    ) -> ResolvedDoc {
        let view = materialize(db, keys).await.unwrap();
        resolve(files, keys, view.docs.get(doc_id).unwrap(), &BTreeMap::new()).await.unwrap()
    }

    /// The three-way line merge, the clean case: edits to different lines weave together with nobody asked.
    #[tokio::test]
    async fn non_overlapping_edits_merge_clean() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"alpha\nbeta\ngamma\n").await;
        let _a =
            save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"ALPHA\nbeta\ngamma\n").await;
        let _b =
            save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"alpha\nbeta\nGAMMA\n").await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Merged);
        assert_eq!(r.body.unwrap(), "ALPHA\nbeta\nGAMMA\n", "both edits present, no questions");
    }

    /// The inline conflict: the same line edited both ways - the conflict rides inline, labeled, and both
    /// sides' words are in the text.
    #[tokio::test]
    async fn overlapping_edits_present_the_conflict_in_the_document() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"the hat is red\n").await;
        let _a = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"the hat is blue\n").await;
        let _b = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"the hat is green\n").await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert!(body.contains("the hat is blue"), "ours present:\n{body}");
        assert!(body.contains("the hat is green"), "theirs present:\n{body}");
        assert!(body.contains("<<<<<<<") && body.contains(">>>>>>>"), "markers present:\n{body}");
        assert!(body.contains("from computer "), "sides carry device labels:\n{body}");
    }

    /// The field-wise title merge: a rename on one side, a body edit on the other - orthogonal fields, both win.
    #[tokio::test]
    async fn rename_and_edit_merge_field_wise() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "scratch", b"alpha\nbeta\n").await;
        let _rename =
            save(&db, &key, &keys, &files, doc_id, vec![v1], "the hat essay", b"alpha\nbeta\n")
                .await;
        let _edit =
            save(&db, &key, &keys, &files, doc_id, vec![v1], "scratch", b"alpha\nbeta\nnew line\n")
                .await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Merged);
        assert_eq!(r.title, "the hat essay", "the rename wins the title");
        assert_eq!(r.body.unwrap(), "alpha\nbeta\nnew line\n", "the edit wins the body");
    }

    /// Three-plus genuinely distinct heads: the whole-document conflict - every side in full.
    /// Degraded, still lossless.
    #[tokio::test]
    async fn three_way_divergence_presents_every_side() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"base\n").await;
        for body in [b"base one\n".as_slice(), b"base two\n", b"base three\n"] {
            save(&db, &key, &keys, &files, doc_id, vec![v1], "t", body).await;
        }

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        for text in ["base one", "base two", "base three"] {
            assert!(body.contains(text), "{text} present:\n{body}");
        }
    }

    /// The reason the formats split: a Marquee document presents a conflict with `:::conflict`
    /// vocabulary, not git markers - and both sides' words are inside, so the unknowing-renderer
    /// shrug is still lossless.
    #[tokio::test]
    async fn marquee_conflicts_use_directive_vocabulary_not_markers() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let m = Format::Marquee;
        let v1 =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![], "t", b"the hat is *red*\n", m).await;
        let _a =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"the hat is *blue*\n", m)
                .await;
        let _b =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"the hat is *green*\n", m)
                .await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert!(body.contains(":::conflict"), "marquee vocabulary, not markers:\n{body}");
        assert!(
            body.contains(":::variant"),
            "one variant block per side (the renderers' name - not \"version\"):\n{body}"
        );
        assert!(!body.contains("<<<<<<<"), "no git markers in a marquee doc:\n{body}");
        assert!(body.contains("*blue*") && body.contains("*green*"), "both sides' words present");
    }

    /// The mixed-dialect trap (field-found 2026-08-01: "the first half of the conflict wore
    /// `:::conflict`, the second half wore `=======`/`>>>>>>>`"): a content line that LOOKS
    /// like a marker, sitting inside a disputed hunk, is undecidable from diffy's marked TEXT
    /// - a `=======` of the user's own in the ours side reads exactly like the separator, the
    /// translation switches sides early, and the real separator then falls through as
    /// literal git syntax. The presentation must therefore be built from merge STRUCTURE,
    /// never re-parsed from marker text. Both sides carry the trap so the assertion holds
    /// whichever side house order makes "ours".
    #[tokio::test]
    async fn marker_lookalike_content_inside_a_hunk_stays_content() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let m = Format::Marquee;
        let v1 =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![], "t", b"intro\nalpha\ntail\n", m)
                .await;
        let _a = save_fmt(
            &db,
            &key,
            &keys,
            &files,
            doc_id,
            vec![v1],
            "t",
            b"intro\nTitle A\n=======\nchanged A\ntail\n",
            m,
        )
        .await;
        let _b = save_fmt(
            &db,
            &key,
            &keys,
            &files,
            doc_id,
            vec![v1],
            "t",
            b"intro\nTitle B\n=======\nchanged B\ntail\n",
            m,
        )
        .await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert!(body.contains(":::conflict"), "marquee vocabulary:\n{body}");
        assert!(
            !body.contains("<<<<<<<") && !body.contains(">>>>>>>"),
            "no git markers in a marquee doc:\n{body}"
        );
        // The discriminator: each side's heading, lookalike line, and edit stay TOGETHER in
        // one variant - no directive seam may split them, which is exactly what the old
        // text-reparsing translation did at the lookalike.
        for side in ["A", "B"] {
            let start = body.find(&format!("Title {side}")).unwrap();
            let end = body.find(&format!("changed {side}")).unwrap();
            assert!(
                start < end && !body[start..end].contains(":::"),
                "side {side}'s lines were split across variants:\n{body}"
            );
        }
        assert_eq!(
            body.matches("=======").count(),
            2,
            "both lookalike lines survive as content, none consumed, none synthesized:\n{body}"
        );
    }

    /// The same divergence in a plaintext doc gets git markers, not directives - the split is
    /// real and dispatched on `format`.
    #[tokio::test]
    async fn plaintext_conflicts_use_markers_not_directives() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"the hat is red\n").await;
        let _a = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"the hat is blue\n").await;
        let _b = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"the hat is green\n").await;

        let body = resolve_doc(&db, &keys, &files, &doc_id).await.body.unwrap();
        assert!(body.contains("<<<<<<<"), "plaintext gets markers:\n{body}");
        assert!(!body.contains(":::conflict"), "and never marquee vocabulary");
    }

    /// The image case: a binary body round-trips as a document, byte-for-byte, and `resolve`
    /// never touches the bytes (no utf8, no diffy). WebP magic + some non-utf8 bytes.
    #[tokio::test]
    async fn webp_body_round_trips_and_resolve_leaves_binary_alone() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        // RIFF....WEBP header + bytes that are deliberately not valid UTF-8 (0xFF, 0xFE).
        let webp = [
            b"RIFF".as_slice(),
            &[0x1a, 0x00, 0x00, 0x00],
            b"WEBP",
            &[0xff, 0xfe, 0x00, 0x80, 0x7f],
        ]
        .concat();

        let doc_id = new_doc_id();
        let v1 =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![], "sunset", &webp, Format::Avif).await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        let head = doc.display_head().unwrap();
        assert_eq!(head.header.format, Some(2), "recorded as avif");

        // Byte-identical round trip.
        let got = read_body(&files, &keys, head).await.unwrap().unwrap();
        assert_eq!(got, webp, "the image comes back exactly");

        // resolve() must NOT mangle the binary: single head, no synthesized body.
        let r = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap();
        assert_eq!(r.resolution, Resolution::Single);
        assert_eq!(r.body, None, "binary is served separately, not inlined");

        // Diverge it: two different images from one parent. Keep-both, still no merge attempt.
        let other = [b"RIFF\x1a\x00\x00\x00WEBP".as_slice(), &[0x01, 0x02, 0x03]].concat();
        let _a =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![v1], "sunset", &other, Format::Avif)
                .await;
        let _b = save_fmt(
            &db,
            &key,
            &keys,
            &files,
            doc_id,
            vec![v1],
            "sunset",
            &webp[..webp.len() - 1],
            Format::Avif,
        )
        .await;
        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        let r = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap();
        assert_eq!(r.resolution, Resolution::Conflict, "two images diverge -> keep both");
        assert!(doc.diverged());
    }

    /// Binary can't merge - divergence is keep-both. But the plaintext fingerprint still catches
    /// "secretly the same file": two devices that independently set the *same* image collapse to
    /// one logical head (the twin collapse, format-agnostic). Same bytes but a different title stays diverged
    /// - the rename is real, exactly as for text.
    #[tokio::test]
    async fn identical_binary_saves_collapse_by_fingerprint_but_renames_stay_diverged() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let img = [b"RIFF\x1a\x00\x00\x00WEBP".as_slice(), &[0x01, 0x02, 0x03]].concat();
        let replacement = [b"RIFF\x1a\x00\x00\x00WEBP".as_slice(), &[0x09, 0x09, 0x09]].concat();

        // Two devices replace the same original with the SAME new image, same title.
        let doc_id = new_doc_id();
        let v1 =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![], "pic", &img, Format::Avif).await;
        let a =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![v1], "pic", &replacement, Format::Avif)
                .await;
        let b =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![v1], "pic", &replacement, Format::Avif)
                .await;
        assert_ne!(a, b, "distinct versions on distinct saves");

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.heads.len(), 2, "the DAG truthfully holds both");
        assert_eq!(doc.logical_heads.len(), 1, "same bytes + title -> not a real divergence");
        assert!(!doc.diverged());

        // Same replacement bytes, DIFFERENT title -> a real difference, stays diverged.
        let doc2 = new_doc_id();
        let w1 = save_fmt(&db, &key, &keys, &files, doc2, vec![], "pic", &img, Format::Avif).await;
        save_fmt(&db, &key, &keys, &files, doc2, vec![w1], "sunset", &replacement, Format::Avif)
            .await;
        save_fmt(&db, &key, &keys, &files, doc2, vec![w1], "sunrise", &replacement, Format::Avif)
            .await;
        let view = materialize(&db, &keys).await.unwrap();
        assert_eq!(
            view.docs.get(&doc2).unwrap().logical_heads.len(),
            2,
            "same image, different title = a genuine divergence"
        );
    }

    // -------------------------------------------------------------------------------------
    // Adversarial cases: malformed DAGs, degenerate merges, and determinism.

    /// A client asserts a parent that does not exist (GC'd, or a bug). Must not panic, must
    /// treat the child as a head, must degrade to a conflict presentation (no fork point) - and
    /// crucially must never lose the child's words.
    #[tokio::test]
    async fn orphan_parent_is_a_head_and_degrades_safely() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let real = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"real start").await;
        // Sibling claims a parent that was never written.
        let phantom = [0xAB; 32];
        let orphan =
            save(&db, &key, &keys, &files, doc_id, vec![phantom], "t", b"orphan words").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        let mut heads = doc.heads.clone();
        heads.sort();
        let mut expect = vec![real, orphan];
        expect.sort();
        assert_eq!(heads, expect, "both are heads; the phantom is not");
        // No common ancestor -> conservative conflict, both bodies present.
        let r = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap();
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert!(body.contains("real start") && body.contains("orphan words"));
    }

    /// A parent hash that belongs to a DIFFERENT document. The materializer is per-doc, so it's
    /// a phantom within this doc - same safe degradation, no cross-doc leakage.
    #[tokio::test]
    async fn cross_document_parent_is_treated_as_phantom() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let other_doc = new_doc_id();
        let alien =
            save(&db, &key, &keys, &files, other_doc, vec![], "other", b"other doc body").await;

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"mine").await;
        let child = save(&db, &key, &keys, &files, doc_id, vec![alien], "t", b"mine, edited").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        // v1 and child are both heads (child's only claimed parent lives in another doc).
        assert_eq!(doc.versions.len(), 2, "the alien parent is not pulled into this doc");
        assert!(doc.heads.contains(&v1) && doc.heads.contains(&child));
        let r = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap();
        assert!(r.body.unwrap().contains("mine, edited"), "no words lost");
    }

    /// A genuine echo cascade: two reverts at DIFFERENT depths both fold, leaving the one real
    /// head. (Same-depth echoes would be twins and collapse as twins instead - a cascade only
    /// exists across depths, which is the case worth stressing for termination.)
    #[tokio::test]
    async fn echo_cascade_at_different_depths_folds_to_the_real_head() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"base").await;
        let v2 = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"level two").await;
        let real = save(&db, &key, &keys, &files, doc_id, vec![v2], "t", b"the real thing").await;
        // Each echo is an edit-then-revert (the only shape the no-op bounce lets through): the
        // parent differs, but the content lands back on a fork point. One reverts to v1's
        // content, one to v2's - distinct content, distinct fork depths, so they're not twins.
        let junk_a = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"typo a").await;
        let _shallow = save(&db, &key, &keys, &files, doc_id, vec![junk_a], "t", b"base").await;
        let junk_b = save(&db, &key, &keys, &files, doc_id, vec![v2], "t", b"typo b").await;
        let _deep = save(&db, &key, &keys, &files, doc_id, vec![junk_b], "t", b"level two").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.heads.len(), 3, "three live heads: real + two reverts");
        assert_eq!(doc.logical_heads, vec![real], "both echoes fold; the real head stands");
        assert!(!doc.diverged());
    }

    /// The termination guard: many same-content heads. The twin collapse takes them; the fold
    /// never empties the set, and picks the same survivor every run.
    #[tokio::test]
    async fn twin_storm_keeps_exactly_one_deterministically() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"base").await;
        // Five devices independently make the identical edit from v1: five twins.
        for _ in 0..5 {
            save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"base, fixed").await;
        }

        let a = materialize(&db, &keys).await.unwrap();
        let b = materialize(&db, &keys).await.unwrap();
        let da = a.docs.get(&doc_id).unwrap();
        assert_eq!(da.heads.len(), 5, "the DAG holds all five");
        assert_eq!(da.logical_heads.len(), 1, "one survivor, never zero");
        assert_eq!(
            da.logical_heads,
            b.docs.get(&doc_id).unwrap().logical_heads,
            "and the same one every time"
        );
    }

    /// Criss-cross history: two heads share *two* maximal common ancestors. The fold requires
    /// ALL fork points to match, and resolve() degrades a multi-fork merge to a whole-document
    /// conflict - conservative, never a silent wrong merge.
    #[tokio::test]
    async fn criss_cross_history_degrades_conservatively() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        // Two roots (both genesis - no parents), then two children each merging both roots.
        let r1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"root one").await;
        let r2 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"root two").await;
        let m1 = save(&db, &key, &keys, &files, doc_id, vec![r1, r2], "t", b"merge left").await;
        let m2 = save(&db, &key, &keys, &files, doc_id, vec![r1, r2], "t", b"merge right").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        let mut heads = doc.heads.clone();
        heads.sort();
        let mut expect = vec![m1, m2];
        expect.sort();
        assert_eq!(heads, expect);
        assert_eq!(doc.fork_points(&m1, &m2).len(), 2, "two maximal common ancestors");
        let r = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap();
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert!(body.contains("merge left") && body.contains("merge right"));
    }

    /// A body that literally contains conflict markers. Single head: verbatim round-trip
    /// (markers are never parsed back). Diverged: still lossless, if visually gnarly.
    #[tokio::test]
    async fn body_containing_markers_round_trips_and_never_reparses() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let sneaky = "notes on git:\n<<<<<<< HEAD\nmine\n=======\ntheirs\n>>>>>>>\n";
        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", sneaky.as_bytes()).await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Single);
        assert_eq!(r.body.unwrap(), sneaky, "marker-laden prose survives verbatim");

        // Now force a real conflict on top - must still contain both bodies' words.
        let _a =
            save(&db, &key, &keys, &files, doc_id, vec![v1], "t", "one edit\n".as_bytes()).await;
        let _b =
            save(&db, &key, &keys, &files, doc_id, vec![v1], "t", "other edit\n".as_bytes()).await;
        let r2 = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert!(r2.body.unwrap().contains("one edit") || r2.resolution == Resolution::Conflict);
    }

    /// One side deletes everything, the other edits. Must not panic and must not lose the
    /// surviving side's words (whether diffy calls it merged or conflict).
    #[tokio::test]
    async fn empty_side_merge_loses_nothing() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"keep\nthis\n").await;
        let _cleared = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"").await;
        let _added =
            save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"keep\nthis\nand more\n").await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert!(r.body.is_some(), "a body was produced, no panic");
        assert!(r.body.unwrap().contains("and more"), "the added words survive");
    }

    /// A fork off a MID-HISTORY version (not a current head) still diverges correctly.
    #[tokio::test]
    async fn fork_from_deep_in_history() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"one\n").await;
        let v2 = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"one\ntwo\n").await;
        let _v3 = save(&db, &key, &keys, &files, doc_id, vec![v2], "t", b"one\ntwo\nthree\n").await;
        // Someone forks off v1, deep behind the current head v3.
        let _alt = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"one\nBRANCH\n").await;

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert!(doc.diverged(), "the deep fork is a real divergence");
        let body = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap().body.unwrap();
        assert!(body.contains("three") && body.contains("BRANCH"), "both branches present");
    }

    #[tokio::test]
    async fn undecryptable_headers_are_counted_not_hidden() {
        let db = test_db().await;
        let key = signer(1);
        let write_keys = EpochKeys::single(3, [9u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        save(&db, &key, &write_keys, &files, doc_id, vec![], "secret", b"x").await;

        // A device that never got epoch 3 (revoked before, or adopted without the re-seal).
        let wrong_keys = EpochKeys::single(3, [1u8; 32]);
        let view = materialize(&db, &wrong_keys).await.unwrap();
        assert!(view.docs.is_empty());
        assert_eq!(view.undecryptable, 1);
    }

    /// The persisted fold: one `doc_versions` row per version, the watermark stops refetching,
    /// and a forced refold over the populated table (watermarks wiped, rows kept - the shape
    /// two concurrent catch-ups produce) changes nothing: INSERT OR IGNORE is the idempotence.
    #[tokio::test]
    async fn persisted_fold_is_idempotent_and_watermarked() {
        let db = test_db().await;
        let key = signer(1);
        let author_hex = hex::encode(key.verifying_key().to_bytes());
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"one").await;
        let v2 = save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"one two").await;

        let view = materialize(&db, &keys).await.unwrap();
        assert_eq!(view.docs.get(&doc_id).unwrap().heads, vec![v2]);
        assert_eq!(
            crate::record::imaol::view_watermark(&db, &author_hex, service::DOCUMENTS_PRIVATE)
                .await,
            Some(1),
            "both headers folded, watermark at the chain head"
        );

        async fn rows(db: &Db) -> Vec<(Vec<u8>,)> {
            db.fetch_all("SELECT entry_hash FROM doc_versions ORDER BY entry_hash", ())
                .await
                .unwrap()
        }
        let before = rows(&db).await;
        assert_eq!(before.len(), 2, "one row per version");

        crate::record::imaol::reset_watermarks_for_test(&db).await;
        let again = materialize(&db, &keys).await.unwrap();
        assert_eq!(again.docs.get(&doc_id).unwrap().heads, vec![v2]);
        assert_eq!(rows(&db).await, before, "refold changed nothing");
        assert_eq!(
            crate::record::imaol::view_watermark(&db, &author_hex, service::DOCUMENTS_PRIVATE)
                .await,
            Some(1)
        );
    }

    /// The stall rule for headers: a key-set that can't open the chain folds nothing and leaves
    /// no watermark, so the read that CAN open it (the key arrived via adoption resealing)
    /// starts from the top and completes.
    #[tokio::test]
    async fn stalled_header_fold_recovers_when_the_key_arrives() {
        let db = test_db().await;
        let key = signer(1);
        let author_hex = hex::encode(key.verifying_key().to_bytes());
        let keys = EpochKeys::single(3, [9u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        save(&db, &key, &keys, &files, doc_id, vec![], "t", b"words").await;

        let wrong_keys = EpochKeys::single(3, [1u8; 32]);
        let view = materialize(&db, &wrong_keys).await.unwrap();
        assert!(view.docs.is_empty());
        assert_eq!(view.undecryptable, 1);
        assert_eq!(
            crate::record::imaol::view_watermark(&db, &author_hex, service::DOCUMENTS_PRIVATE)
                .await,
            None,
            "stalled at the chain's first entry: no watermark row at all"
        );

        let view = materialize(&db, &keys).await.unwrap();
        assert_eq!(view.docs.get(&doc_id).unwrap().versions.len(), 1);
        assert_eq!(view.undecryptable, 0);
        assert_eq!(
            crate::record::imaol::view_watermark(&db, &author_hex, service::DOCUMENTS_PRIVATE)
                .await,
            Some(0)
        );
    }

    /// heads_for answers in the order it was asked - a repeat repeated, an unknown id absent -
    /// however many statements it takes (`HEADS_A_STATEMENT` a statement, 2026-10-13).
    #[tokio::test]
    async fn heads_for_answers_in_the_order_asked_across_statements() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let mut ids = Vec::new();
        for n in 0..(HEADS_A_STATEMENT + 7) {
            let doc_id = new_doc_id();
            save(&db, &key, &keys, &files, doc_id, vec![], &format!("d{n}"), b"words").await;
            ids.push(doc_id);
        }
        let mut asked: Vec<[u8; 16]> = ids.iter().rev().copied().collect();
        asked.insert(3, ids[0]); // a repeat
        asked.insert(5, [0xee; 16]); // unknown
        let rows = heads_for(&db, &keys, &asked).await.unwrap();
        let known: Vec<[u8; 16]> = asked.iter().copied().filter(|id| *id != [0xee; 16]).collect();
        assert_eq!(rows.iter().map(|r| r.doc_id).collect::<Vec<_>>(), known);
        let titled = rows.iter().find(|r| r.doc_id == ids[2]).unwrap();
        assert_eq!(titled.title, "d2");
    }

    /// doc_heads is the resolver memoized, not a second opinion: after saves (divergence
    /// included) the row matches what materialize + display_head derive; rebuild_views wipes
    /// it; the next keyed read re-derives the identical row from doc_versions.
    #[tokio::test]
    async fn doc_heads_memoizes_the_resolver_and_survives_rebuild() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"start").await;
        save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, more").await;
        save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"start, other").await;

        let (rows, undecryptable) = list_heads(&db, &keys).await.unwrap();
        assert_eq!(undecryptable, 0);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        let head = doc.display_head().unwrap();
        assert_eq!(row.doc_id, doc_id);
        assert_eq!(row.head, head.hash, "memo names the resolver's display head");
        assert_eq!(row.title, head.header.title);
        assert_eq!(row.file_hash, head.header.file_hash);
        assert_eq!(row.logical_heads, doc.logical_heads.len());
        assert!(row.diverged, "two distinct siblings: diverged is memoized");
        assert_eq!(row.head_ms, head.timestamp_ms);
        assert_eq!(
            row.genesis_ms,
            doc.versions.get(&v1).unwrap().timestamp_ms,
            "genesis is the parentless version's claimed stamp"
        );

        // Rebuild wipes the memo (the disposability proof)...
        crate::record::imaol::rebuild_views(&db).await.unwrap();
        let (count,): (i64,) = db.fetch_one("SELECT COUNT(*) FROM doc_heads", ()).await.unwrap();
        assert_eq!(count, 0, "rebuild clears the memoized view");

        // ...and the next keyed read re-derives the exact same answer from the log.
        let (rows2, _) = list_heads(&db, &keys).await.unwrap();
        assert_eq!(rows2.len(), 1);
        assert_eq!(rows2[0].head, row.head);
        assert_eq!(rows2[0].genesis_ms, row.genesis_ms);
        assert_eq!(rows2[0].head_ms, row.head_ms);
        assert_eq!(rows2[0].logical_heads, row.logical_heads);
    }

    /// The field report of 2026-07-25, verbatim: base A-B-C-D; one computer appends E,F (as
    /// autosave does it - two saves, a chain); the other inserts X and Y mid-document and
    /// appends ZZZ (three saves, a chain). Expectation: X and Y merge in smoothly, ONE
    /// conflict hunk at the tail (E,F vs ZZZ) - never a whole-document conflict. Multi-hop
    /// chains are the shape real autosave produces, so the fork point is several ancestors
    /// deep on both sides.
    #[tokio::test]
    async fn autosave_chains_merge_per_hunk_not_whole_document() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let base = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"A\nB\nC\nD\n").await;

        // Computer one: appends, two autosaves deep.
        let a1 = save(&db, &key, &keys, &files, doc_id, vec![base], "t", b"A\nB\nC\nD\nE\n").await;
        let a2 = save(&db, &key, &keys, &files, doc_id, vec![a1], "t", b"A\nB\nC\nD\nE\nF\n").await;

        // Computer two: inserts mid-document and appends, three autosaves deep.
        let b1 = save(&db, &key, &keys, &files, doc_id, vec![base], "t", b"A\nX\nB\nC\nD\n").await;
        let b2 = save(&db, &key, &keys, &files, doc_id, vec![b1], "t", b"A\nX\nB\nY\nC\nD\n").await;
        let b3 =
            save(&db, &key, &keys, &files, doc_id, vec![b2], "t", b"A\nX\nB\nY\nC\nD\nZZZ\n").await;
        let _ = (a2, b3);

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.logical_heads.len(), 2, "a genuine two-sided fork");

        let r = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap();
        assert_eq!(r.resolution, Resolution::Conflict, "the tail genuinely conflicts");
        let body = r.body.unwrap();
        // The insertions merged in smoothly - they appear OUTSIDE any conflict fence...
        let clean_prefix = body.split("<<<<<<<").next().unwrap();
        assert!(
            clean_prefix.contains("X\n") && clean_prefix.contains("Y\n"),
            "X and Y merge without conflict:\n{body}"
        );
        // ...and exactly one conflict hunk exists, containing the two tails.
        assert_eq!(
            body.matches("<<<<<<<").count(),
            1,
            "one hunk, not a whole-document conflict:\n{body}"
        );
        assert!(body.contains("ZZZ") && body.contains("E\nF"), "both tails present:\n{body}");
    }

    /// The criss-cross RESCUE: a document whose past holds a raced resolution (both sides
    /// once merged the same fork - two maximal fork points forever after) must still merge
    /// future two-sided edits per-hunk, via the virtual base (the fork points merged over
    /// their own common ancestor). Without this, one race anywhere in history degraded every
    /// later fork to a whole-document conflict - the field report of 2026-07-25.
    #[tokio::test]
    async fn criss_cross_scars_still_merge_per_hunk() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        // A common genesis, a fork, and a RACED resolution: both merge saves list both heads.
        let g = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"A\nB\nC\nD\n").await;
        let h1 = save(&db, &key, &keys, &files, doc_id, vec![g], "t", b"A\nB\nC\nD\nfoo\n").await;
        let h2 = save(&db, &key, &keys, &files, doc_id, vec![g], "t", b"A\nB\nC\nD\nbar\n").await;
        let m1 = save(&db, &key, &keys, &files, doc_id, vec![h1, h2], "t", b"A\nB\nC\nD\n").await;
        let m2 =
            save(&db, &key, &keys, &files, doc_id, vec![h1, h2], "t", b"A\nB\nC\nD\n!\n").await;

        // On the scarred document, the user's clean two-sided edit: appends on one side,
        // mid-document insertions plus a different tail on the other.
        let e1 =
            save(&db, &key, &keys, &files, doc_id, vec![m1, m2], "t", b"A\nB\nC\nD\n!\nE\nF\n")
                .await;
        let e2 = save(
            &db,
            &key,
            &keys,
            &files,
            doc_id,
            vec![m1, m2],
            "t",
            b"A\nX\nB\nY\nC\nD\n!\nZZZ\n",
        )
        .await;
        let _ = (e1, e2);

        let view = materialize(&db, &keys).await.unwrap();
        let doc = view.docs.get(&doc_id).unwrap();
        assert_eq!(doc.logical_heads.len(), 2);
        // The scar is real: the current heads have TWO maximal fork points (m1 and m2).
        let heads: Vec<_> = doc.logical_heads.clone();
        assert_eq!(doc.fork_points(&heads[0], &heads[1]).len(), 2, "criss-cross confirmed");

        let r = resolve(&files, &keys, doc, &BTreeMap::new()).await.unwrap();
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        let clean_prefix = body.split("<<<<<<<").next().unwrap();
        assert!(
            clean_prefix.contains("X\n") && clean_prefix.contains("Y\n"),
            "insertions merge despite the scar:\n{body}"
        );
        assert_eq!(
            body.matches("<<<<<<<").count(),
            1,
            "one tail hunk, not a whole-document conflict:\n{body}"
        );
    }

    /// The Marquee mirror of the per-hunk plaintext test (amended 2026-07-25: the
    /// whole-document conflict presentation was a cure worse than the disease). Non-overlapping
    /// edits merge in; only the disputed tail wears `:::conflict` scaffolding, at line
    /// boundaries.
    #[tokio::test]
    async fn marquee_conflicts_are_per_hunk() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let m = Format::Marquee;
        let base =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![], "t", b"A\nB\nC\nD\n", m).await;
        let _ours =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![base], "t", b"A\nB\nC\nD\nE\nF\n", m)
                .await;
        let _theirs =
            save_fmt(&db, &key, &keys, &files, doc_id, vec![base], "t", b"A\nX\nB\nC\nD\nZZZ\n", m)
                .await;

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        let clean_prefix = body.split(":::conflict").next().unwrap();
        assert!(
            clean_prefix.contains("X\n"),
            "the insertion merged outside the scaffolding:\n{body}"
        );
        assert_eq!(
            body.matches(":::conflict").count(),
            1, // one opener (the closer is spaced: `::: conflict`)
            "exactly one conflict block:\n{body}"
        );
        assert!(body.contains("::: conflict"), "the block closes:\n{body}");
        assert!(
            body.contains(":::variant label=\"from computer"),
            "sides are labeled variant blocks:\n{body}"
        );
        assert!(
            body.contains("when=\"") && !body.contains("when=1"),
            "when is quoted civil time, rendered verbatim - never raw epoch ms:\n{body}"
        );
        assert!(!body.contains("<<<<<<<"), "no git markers in marquee:\n{body}");
        assert!(body.contains("ZZZ") && body.contains("E\nF"), "both tails inside:\n{body}");
    }

    /// The 2026-07-25 field report, reproduced: THREE computers changing the same section
    /// simultaneously fork three ways from one version - and got the whole-document wall,
    /// because three-plus heads skipped merging entirely. Now: one conflict block holding
    /// the three proposals, everything else woven clean outside it.
    #[tokio::test]
    async fn three_way_fork_conflicts_per_hunk_not_whole_document() {
        let db = test_db().await;
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let m = Format::Marquee;
        let base_body = b"### One\nA\n\n### Two\nB\n\n### Five\nE\n";
        let key_a = signer(1);
        let base = save_fmt(&db, &key_a, &keys, &files, doc_id, vec![], "t", base_body, m).await;
        for (byte, one) in [(1u8, "1111111"), (2, "2222222"), (3, "33333333")] {
            let body = format!("### One\n{one}\n\n### Two\nB\n\n### Five\nE\n");
            save_fmt(
                &db,
                &signer(byte),
                &keys,
                &files,
                doc_id,
                vec![base],
                "t",
                body.as_bytes(),
                m,
            )
            .await;
        }

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert_eq!(
            body.matches(":::conflict").count(),
            1,
            "one disputed region, not a whole-document conflict:\n{body}"
        );
        assert_eq!(body.matches(":::variant").count(), 3, "three proposals inside it:\n{body}");
        for one in ["1111111", "2222222", "33333333"] {
            assert!(body.contains(one), "every proposal present:\n{body}");
        }
        let tail = body.rsplit("::: conflict").next().unwrap();
        assert!(
            tail.contains("### Two\nB") && tail.contains("### Five\nE"),
            "the agreed sections live OUTSIDE the scaffolding:\n{body}"
        );
    }

    /// Three heads whose edits don't touch merge fully clean - a case the old always-degrade
    /// rule falsely presented as a conflict.
    #[tokio::test]
    async fn three_heads_with_disjoint_edits_merge_clean() {
        let db = test_db().await;
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let base_body = b"### One\nA\n\n### Two\nB\n\n### Five\nE\n";
        let base = save(&db, &signer(1), &keys, &files, doc_id, vec![], "t", base_body).await;
        let edits: [&[u8]; 3] = [
            b"### One\nAAAA\n\n### Two\nB\n\n### Five\nE\n",
            b"### One\nA\n\n### Two\nBBBB\n\n### Five\nE\n",
            b"### One\nA\n\n### Two\nB\n\n### Five\nEEEE\n",
        ];
        for (byte, body) in edits.iter().enumerate() {
            save(&db, &signer(byte as u8 + 1), &keys, &files, doc_id, vec![base], "t", body).await;
        }

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Merged, "disjoint edits weave clean");
        let body = r.body.unwrap();
        assert_eq!(
            body, "### One\nAAAA\n\n### Two\nBBBB\n\n### Five\nEEEE\n",
            "all three edits present, no scaffolding"
        );
    }

    /// The plaintext mirror of the three-way field case: one marker region (the house chain,
    /// one `<<<<<<<` per side), agreed text outside it.
    #[tokio::test]
    async fn three_way_plaintext_conflicts_per_hunk() {
        let db = test_db().await;
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let base = save(&db, &signer(1), &keys, &files, doc_id, vec![], "t", b"A\nB\nC\n").await;
        for (byte, first) in [(1u8, "X"), (2, "Y"), (3, "Z")] {
            let body = format!("{first}\nB\nC\n");
            save(&db, &signer(byte), &keys, &files, doc_id, vec![base], "t", body.as_bytes()).await;
        }

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert_eq!(body.matches("<<<<<<<").count(), 3, "one opener per side:\n{body}");
        assert_eq!(body.matches(">>>>>>>").count(), 1, "one disputed region:\n{body}");
        assert!(
            body.ends_with(">>>>>>>\nB\nC\n"),
            "the agreed tail lives outside the markers:\n{body}"
        );
    }

    /// Three-plus heads WITHOUT a single shared fork point (a criss-cross among them) still
    /// degrade to the whole-document conflict - the N-way alignment needs one base to stand
    /// on, and when history can't name one, conservative-and-lossless wins as ever.
    #[tokio::test]
    async fn three_heads_with_crisscross_history_degrade_to_whole_document() {
        let db = test_db().await;
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();

        let doc_id = new_doc_id();
        let m = Format::Marquee;
        let root =
            save_fmt(&db, &signer(1), &keys, &files, doc_id, vec![], "t", b"SHARED\n", m).await;
        let v1 =
            save_fmt(&db, &signer(1), &keys, &files, doc_id, vec![root], "t", b"SHARED\nv1\n", m)
                .await;
        let v2 =
            save_fmt(&db, &signer(2), &keys, &files, doc_id, vec![root], "t", b"SHARED\nv2\n", m)
                .await;
        // Three racing resolutions of the same fork: every head descends from BOTH v1 and
        // v2, so the maximal common ancestors are {v1, v2} - no single base.
        for (byte, text) in [(1u8, "m1"), (2, "m2"), (3, "m3")] {
            let body = format!("SHARED\n{text}\n");
            save_fmt(
                &db,
                &signer(byte),
                &keys,
                &files,
                doc_id,
                vec![v1, v2],
                "t",
                body.as_bytes(),
                m,
            )
            .await;
        }

        let r = resolve_doc(&db, &keys, &files, &doc_id).await;
        assert_eq!(r.resolution, Resolution::Conflict);
        let body = r.body.unwrap();
        assert_eq!(
            body.matches("SHARED").count(),
            3,
            "whole-document form: every side in full:\n{body}"
        );
    }

    fn tokens_of(rows: &[SearchRow], doc_id: &[u8; 16]) -> Vec<String> {
        let hex = hex::encode(doc_id);
        rows.iter()
            .find(|r| r.doc_id == hex)
            .map(|r| r.tokens.split(' ').map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// The index reads title + body, normalized: lowercased unique words, punctuation split,
    /// the 2..=32 length band applied (so "a" and a 40-char noise run don't index).
    #[tokio::test]
    async fn search_index_tokenizes_title_and_body() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let doc_id = new_doc_id();
        save(&db, &key, &keys, &files, doc_id, vec![], "Quick Fox", b"The QUICK brown fox. A x!")
            .await;

        let rows = search_rows(&db, &keys, &files, &BTreeMap::new(), "").await.unwrap();
        let tokens = tokens_of(&rows, &doc_id);
        for want in ["quick", "fox", "brown", "the"] {
            assert!(tokens.contains(&want.to_string()), "has {want}: {tokens:?}");
        }
        assert!(!tokens.contains(&"a".to_string()), "single letters dropped");
        assert!(!tokens.contains(&"x".to_string()), "single letters dropped");
        // "QUICK" and "quick" fold to one token.
        assert_eq!(tokens.iter().filter(|t| *t == "quick").count(), 1);
    }

    /// A Marquee note's row carries the links its body makes (2026-09-30, the Writer's Links
    /// column), the author's own documents marked; an edit that drops a link drops it from the row;
    /// and a plain page's brackets are only brackets.
    #[tokio::test]
    async fn search_rows_carry_a_marquee_body_s_links() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let root_hex = hex::encode([3u8; 32]);
        let (note, target, plain) = (new_doc_id(), new_doc_id(), new_doc_id());
        let target_hex = hex::encode(target);
        let body = format!("see [the other one](/ringtome/user/{root_hex}/doc/{target_hex}) and [the web](https://example.com)");
        let v1 = save_fmt(
            &db,
            &key,
            &keys,
            &files,
            note,
            vec![],
            "linker",
            body.as_bytes(),
            Format::Marquee,
        )
        .await;
        save(&db, &key, &keys, &files, plain, vec![], "plain", body.as_bytes()).await;

        let rows = search_rows(&db, &keys, &files, &BTreeMap::new(), &root_hex).await.unwrap();
        let links_of = |rows: &[SearchRow], id: &[u8; 16]| {
            rows.iter().find(|r| r.doc_id == hex::encode(id)).unwrap().links.clone()
        };
        let links = links_of(&rows, &note);
        assert_eq!(links.len(), 2);
        assert_eq!(
            (links[0].text.as_str(), links[0].doc.as_deref()),
            ("the other one", Some(target_hex.as_str()))
        );
        assert_eq!((links[1].to.as_str(), links[1].doc.as_deref()), ("https://example.com", None));
        assert!(links_of(&rows, &plain).is_empty(), "a plain page has no links");

        // Served from the cache, the links come back as they went in.
        let again = search_rows(&db, &keys, &files, &BTreeMap::new(), &root_hex).await.unwrap();
        assert_eq!(links_of(&again, &note), links);

        save_fmt(
            &db,
            &key,
            &keys,
            &files,
            note,
            vec![v1],
            "linker",
            b"no links now",
            Format::Marquee,
        )
        .await;
        let after = search_rows(&db, &keys, &files, &BTreeMap::new(), &root_hex).await.unwrap();
        assert!(links_of(&after, &note).is_empty(), "the edit dropped them");
    }

    /// Annotation text (a long description, tags) is indexed alongside the body - the whole
    /// point of folding annotations into the doc's row rather than a separate kind.
    #[tokio::test]
    async fn search_index_includes_annotation_text() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let doc_id = new_doc_id();
        save(&db, &key, &keys, &files, doc_id, vec![], "t", b"body words").await;

        let mut annots = BTreeMap::new();
        annots.insert(doc_id, "marzipan confectionery\ndessert".to_string());
        let rows = search_rows(&db, &keys, &files, &annots, "").await.unwrap();
        let tokens = tokens_of(&rows, &doc_id);
        for want in ["marzipan", "confectionery", "dessert", "body", "words"] {
            assert!(tokens.contains(&want.to_string()), "has {want}: {tokens:?}");
        }
    }

    /// The staleness fingerprint: an unchanged doc is served from the cached row (no rewrite),
    /// an edited body re-indexes, and a changed annotation re-indexes even with the body fixed.
    #[tokio::test]
    async fn search_rows_refresh_only_when_inputs_change() {
        let db = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let files = FileStore::memory();
        let doc_id = new_doc_id();
        let v1 = save(&db, &key, &keys, &files, doc_id, vec![], "t", b"alpha").await;

        async fn fp(db: &Db, doc_id: &[u8; 16]) -> Vec<u8> {
            db.fetch_one::<(Vec<u8>,)>(
                "SELECT fp FROM doc_search WHERE doc_id = ?1",
                (doc_id.to_vec(),),
            )
            .await
            .unwrap()
            .0
        }

        let rows = search_rows(&db, &keys, &files, &BTreeMap::new(), "").await.unwrap();
        assert!(tokens_of(&rows, &doc_id).contains(&"alpha".to_string()));
        let fp1 = fp(&db, &doc_id).await;

        // Re-run, nothing changed: same fingerprint (served from cache).
        search_rows(&db, &keys, &files, &BTreeMap::new(), "").await.unwrap();
        assert_eq!(fp(&db, &doc_id).await, fp1, "unchanged doc keeps its row");

        // Edit the body: new head, new tokens, new fingerprint.
        save(&db, &key, &keys, &files, doc_id, vec![v1], "t", b"beta").await;
        let rows = search_rows(&db, &keys, &files, &BTreeMap::new(), "").await.unwrap();
        let tokens = tokens_of(&rows, &doc_id);
        assert!(tokens.contains(&"beta".to_string()), "re-indexed: {tokens:?}");
        assert!(!tokens.contains(&"alpha".to_string()), "old body gone: {tokens:?}");
        let fp2 = fp(&db, &doc_id).await;
        assert_ne!(fp2, fp1, "an edit moves the fingerprint");

        // Change only the annotation (body fixed): still re-indexes.
        let mut annots = BTreeMap::new();
        annots.insert(doc_id, "gamma".to_string());
        let rows = search_rows(&db, &keys, &files, &annots, "").await.unwrap();
        assert!(tokens_of(&rows, &doc_id).contains(&"gamma".to_string()));
        assert_ne!(fp(&db, &doc_id).await, fp2, "an annotation change re-indexes");
    }

    /// A body header without its blob (the cross-node reality: headers travel ahead of bodies)
    /// indexes the title now and the body when the blob lands - proven by driving the two
    /// blob-presence states directly, since the fingerprint folds in per-head blob presence.
    #[tokio::test]
    async fn search_reindexes_when_a_body_blob_arrives() {
        let writer = test_db().await;
        let reader = test_db().await;
        let key = signer(1);
        let keys = EpochKeys::single(0, [5u8; 32]);
        let with_blob = FileStore::memory();
        let no_blob = FileStore::memory(); // the reader's store before backfill

        let doc_id = new_doc_id();
        save(&writer, &key, &keys, &with_blob, doc_id, vec![], "Title Here", b"secret body word")
            .await;

        // Deliver the writer's header entries into the reader's log (what sync sends), leaving
        // the body blob behind in the writer's store - exactly the headers-ahead-of-bodies gap.
        let (raw, _) = crate::record::imaol::entry_bytes_page(
            &writer,
            crate::record::imaol::BACKFILL_BATCH,
            None,
        )
        .await
        .unwrap();
        let root = key.verifying_key().to_bytes();
        crate::net::sync::ingest_batch(&reader, root, raw, true, None, None).await.unwrap();

        // Before the blob (reader's own empty store): title indexes, body doesn't.
        let rows = search_rows(&reader, &keys, &no_blob, &BTreeMap::new(), "").await.unwrap();
        let tokens = tokens_of(&rows, &doc_id);
        assert!(tokens.contains(&"title".to_string()), "title indexed: {tokens:?}");
        assert!(!tokens.contains(&"secret".to_string()), "body not here yet: {tokens:?}");

        // The blob arrives (backfill) - the writer's store now stands in as the reader's, blob
        // present. Same log, no chain change: the fingerprint moves on body presence alone.
        let rows = search_rows(&reader, &keys, &with_blob, &BTreeMap::new(), "").await.unwrap();
        let tokens = tokens_of(&rows, &doc_id);
        assert!(tokens.contains(&"secret".to_string()), "body now indexed: {tokens:?}");
    }

    /// A public post edits forever (2026-10-02; it froze a day after genesis from 2026-08-15): a
    /// version years after the first is the head like any other, on the public lane as on the
    /// private - the day bounds only how long rebroadcast copies are kept current.
    #[test]
    fn a_public_edit_years_later_is_the_head() {
        let day = 24 * 60 * 60 * 1000;
        let version = |hash: u8, t: i64, parents: Vec<[u8; 32]>| Version {
            hash: [hash; 32],
            timestamp_ms: t,
            author: [0u8; 32],
            header: DocHeaderPlain {
                im: false,
                dated_ms: None,
                animation: false,
                part_of: None,
                trusted_only: false,
                settled: false,
                doc_id: [1u8; 16],
                parents,
                file_hash: [hash; 32],
                body_hash: [hash; 32],
                title: format!("v{hash}"),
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
            },
        };
        let build = |lane: &str, edit_at: i64| {
            let mut doc = Doc { lane: lane.to_string(), ..Doc::default() };
            let v1 = version(1, 1_000, vec![]);
            let v2 = version(2, edit_at, vec![v1.hash]);
            doc.versions.insert(v1.hash, v1);
            doc.versions.insert(v2.hash, v2);
            doc.thread();
            doc
        };

        // The same day, a day after, and four hundred days after: the edit is the head.
        for at in [1_000 + day - 1, 1_000 + day + 1, 1_000 + day * 400] {
            assert_eq!(
                build("public", at).display_head().unwrap().header.title,
                "v2",
                "an edit at {at}"
            );
        }
        // And a private note, as ever.
        assert_eq!(build("private", 1_000 + day * 400).display_head().unwrap().header.title, "v2");
    }
}
