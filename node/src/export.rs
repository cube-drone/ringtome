//! Exports (plans/EXPORT.md): a persona, whole, as one `.zip` a person can keep and read without
//! us - every note in each rendering a reader might open (`.mq`, `.md`, `.yml.md`, `.txt`,
//! `.yml.txt`, `.horsedrawing`), its pictures and sounds as their stored bytes, its posts opened,
//! and its profile, contacts, chats and bank - in folders by notebook and section.
//!
//! **No keys** (ruling 3): no signing key, no spare key, and no sealing key - `trusted_key` is
//! dropped from every note's metadata. The zip is content; moving a persona is adoption's job.
//!
//! **One queue, one export at a time, node-wide**: an export reads everything a persona holds and
//! compresses it, and a server with many people runs them in turn ([`Exports`]'s permit). Per
//! persona, **one export**: starting another cancels the one queued or running and deletes the last
//! zip. The zip is written as `.partial` and renamed when whole, so `<data>/exports/<root>.zip` is
//! always a finished export - and a restart, which forgets the queue, still finds it ready.
//!
//! **The writing happens on a thread of its own** ([`writer`]): compression is CPU work, and the
//! store's reads are async. The reads send each file down a channel to a blocking thread that owns
//! the zip; a cancelled export drops its end, and the thread throws its partial file away.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;

use crate::auth::Session;
use crate::error::AppError;
use crate::record::documents::Format;
use crate::AppState;

/// The annotation fields that are bookkeeping, not anything a person said: a sealing key (ruling
/// 3) and the publishing machinery's own notes.
const BOOKKEEPING: &[&str] = &[
    crate::record::store::TRUSTED_KEY,
    crate::record::store::PUBLISHED_HEAD,
    crate::record::store::PUBLISH_PLAN,
    crate::record::store::PUBLISH_REFUSED,
];

/// How many chat lines a page of history asks for, walking a room back to its start.
const CHAT_PAGE: i64 = crate::chat::HISTORY_PAGE;

/// What an export takes (Curtis, 2026-11-23: "select, while configuring the export, if they want
/// 'public posts', 'private documents', 'audio', 'images'"). Everything, unless a part is left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Choice {
    /// The posts, opened, and the profile.
    #[serde(default = "yes")]
    pub public: bool,
    /// Notes and drawings, and the persona's own books: contacts, chats, the ledger.
    #[serde(default = "yes")]
    pub private: bool,
    /// Sounds, and each mixtape as a playlist.
    #[serde(default = "yes")]
    pub audio: bool,
    /// Pictures and video.
    #[serde(default = "yes")]
    pub images: bool,
}

fn yes() -> bool {
    true
}

impl Default for Choice {
    fn default() -> Self {
        Self { public: true, private: true, audio: true, images: true }
    }
}

impl Choice {
    /// Whether a private document of this format is taken.
    fn takes(&self, format: Format) -> bool {
        match format {
            Format::OggOpus => self.audio,
            Format::Avif | Format::Apng | Format::WebmAv1 => self.images,
            _ => self.private,
        }
    }
}

/// One persona's export, as its page asks after it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Report {
    /// "none", "queued", "running", "ready", "failed" - or "interrupted": it was queued or running
    /// when the node stopped (2026-10-09: an export on a large account came back to nothing, and
    /// the page could only offer to start again without saying why).
    pub status: &'static str,
    /// While running: "gathering" (reading what there is, before the total is known) or "writing",
    /// and the steps done so far, of how many - a document each, then the profile, lists,
    /// contacts, ledger, chats and README.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    /// When it was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<i64>,
    /// When ready: the zip's size and when it was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub made_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The desktop app shows the file rather than downloading it (backup.rs's rule).
    pub reveal: bool,
}

#[derive(Debug, Clone)]
enum Status {
    Queued,
    Running { phase: &'static str, done: usize, total: usize },
    Failed(String),
}

struct Job {
    generation: u64,
    status: Status,
    task: tokio::task::AbortHandle,
    started_ms: i64,
    /// When its state was last written down (`<root>.json`).
    saved: std::time::Instant,
}

/// A job's state as written beside the zip, so a node that stops and starts again can say what
/// became of it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Saved {
    status: String,
    #[serde(default)]
    done: usize,
    #[serde(default)]
    total: usize,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    started_ms: i64,
}

/// How often a running job's progress is written down: often enough to say how far it got,
/// rarely enough to cost nothing.
const SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// The node's exports: each persona's queued or running one, and the permit that runs them one at
/// a time. A finished export is its file, not an entry here.
#[derive(Clone)]
pub struct Exports {
    jobs: Arc<Mutex<HashMap<String, Job>>>,
    /// One export or import at a time, node-wide (import.rs runs under it too).
    pub(crate) permit: Arc<tokio::sync::Semaphore>,
    generations: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for Exports {
    fn default() -> Self {
        Self {
            jobs: Default::default(),
            permit: Arc::new(tokio::sync::Semaphore::new(1)),
            generations: Default::default(),
        }
    }
}

impl Exports {
    /// A job's new state - written down when it changes kind, and every [`SAVE_EVERY`] while it runs.
    fn set(&self, state: &AppState, root: &str, generation: u64, status: Status) {
        let mut jobs = self.jobs.lock().expect("exports poisoned");
        let Some(job) = jobs.get_mut(root).filter(|j| j.generation == generation) else { return };
        let changed_kind = std::mem::discriminant(&job.status) != std::mem::discriminant(&status)
            || matches!((&job.status, &status), (Status::Running { phase: a, .. }, Status::Running { phase: b, .. }) if a != b);
        job.status = status;
        if changed_kind || job.saved.elapsed() >= SAVE_EVERY {
            job.saved = std::time::Instant::now();
            save(state, root, job);
        }
    }

    /// The job is over (done or failed): a done one is its file from here on, a failed one its
    /// reason, kept across a restart.
    fn end(&self, state: &AppState, root: &str, generation: u64, failed: Option<String>) {
        let mut jobs = self.jobs.lock().expect("exports poisoned");
        if jobs.get(root).is_some_and(|j| j.generation == generation) {
            match failed {
                Some(e) => {
                    if let Some(job) = jobs.get_mut(root) {
                        job.status = Status::Failed(e);
                        save(state, root, job);
                    }
                }
                None => {
                    jobs.remove(root);
                    let _ = std::fs::remove_file(state_path(state, root));
                }
            }
        }
    }
}

fn state_path(state: &AppState, root: &str) -> PathBuf {
    exports_dir(state).join(format!("{root}.json"))
}

fn save(state: &AppState, root: &str, job: &Job) {
    let (status, done, total, error) = match &job.status {
        Status::Queued => ("queued", 0, 0, None),
        Status::Running { done, total, .. } => ("running", *done, *total, None),
        Status::Failed(e) => ("failed", 0, 0, Some(e.clone())),
    };
    let saved = Saved { status: status.into(), done, total, error, started_ms: job.started_ms };
    let _ = std::fs::create_dir_all(exports_dir(state));
    if let Ok(json) = serde_json::to_vec(&saved) {
        let _ = std::fs::write(state_path(state, root), json);
    }
}

fn exports_dir(state: &AppState) -> PathBuf {
    state.config.data_directory.join("exports")
}

/// Where a persona's finished export lives. `root` is hex, checked by the caller's store open.
fn zip_path(state: &AppState, root: &str) -> PathBuf {
    exports_dir(state).join(format!("{root}.zip"))
}

/// Forget a persona's export, for a persona leaving this node: the running one is cancelled and
/// the zip - a decrypted copy of the whole persona - its status file and any partial file go
/// (POLISH_AUDIT item 9, 2026-12-17: eviction and deletion both left the zip behind).
pub fn forget(state: &AppState, root: &str) {
    if let Some(old) = state.exports.jobs.lock().expect("exports poisoned").remove(root) {
        old.task.abort();
    }
    let _ = std::fs::remove_file(zip_path(state, root));
    let _ = std::fs::remove_file(state_path(state, root));
    let partial_prefix = format!("{root}.");
    if let Ok(read) = std::fs::read_dir(exports_dir(state)) {
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&partial_prefix) && name.ends_with(".partial") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Start a persona's export, replacing whatever it had: the queued or running one is cancelled and
/// the last zip deleted, so there is only ever the one on its way.
pub fn start(state: &AppState, root: &str, choice: Choice) -> Report {
    let generation =
        state.exports.generations.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let mut jobs = state.exports.jobs.lock().expect("exports poisoned");
    if let Some(old) = jobs.remove(root) {
        old.task.abort();
    }
    let _ = std::fs::remove_file(zip_path(state, root));
    let _ = std::fs::remove_file(state_path(state, root));
    let task = {
        let (state, root) = (state.clone(), root.to_string());
        tokio::spawn(async move {
            let _permit = match state.exports.permit.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };
            let gathering = Status::Running { phase: "gathering", done: 0, total: 0 };
            state.exports.set(&state, &root, generation, gathering);
            tracing::info!(root = %root, "an export began");
            let outcome = run(&state, &root, generation, choice).await;
            match &outcome {
                Ok(()) => tracing::info!(root = %root, "an export finished"),
                Err(e) => tracing::warn!(root = %root, error = ?e, "an export failed"),
            }
            state.exports.end(&state, &root, generation, outcome.err().map(|e| format!("{e:#}")));
        })
    };
    let job = Job {
        generation,
        status: Status::Queued,
        task: task.abort_handle(),
        started_ms: crate::clock::now_ms(),
        saved: std::time::Instant::now(),
    };
    save(state, root, &job);
    jobs.insert(root.to_string(), job);
    drop(jobs);
    report(state, root)
}

/// Where a persona's export stands.
pub fn report(state: &AppState, root: &str) -> Report {
    let reveal = crate::registration::is_device(state);
    let none = Report {
        status: "none",
        phase: None,
        done: None,
        total: None,
        started_ms: None,
        bytes: None,
        made_ms: None,
        error: None,
        reveal,
    };
    if let Some(job) = state.exports.jobs.lock().expect("exports poisoned").get(root) {
        let started = Report { started_ms: Some(job.started_ms), ..none.clone() };
        return match &job.status {
            Status::Queued => Report { status: "queued", ..started },
            Status::Running { phase, done, total } => Report {
                status: "running",
                phase: Some(phase),
                done: Some(*done),
                total: Some(*total),
                ..started
            },
            Status::Failed(e) => Report { status: "failed", error: Some(e.clone()), ..started },
        };
    }
    // No job here now: what became of the last one, if the node wrote it down.
    if let Some(saved) = std::fs::read(state_path(state, root))
        .ok()
        .and_then(|b| serde_json::from_slice::<Saved>(&b).ok())
    {
        match saved.status.as_str() {
            "queued" | "running" => {
                return Report {
                    status: "interrupted",
                    done: Some(saved.done),
                    total: Some(saved.total),
                    started_ms: Some(saved.started_ms),
                    error: Some(
                        "the server stopped while it was being made - make it again".to_string(),
                    ),
                    ..none
                };
            }
            "failed" => {
                return Report {
                    status: "failed",
                    started_ms: Some(saved.started_ms),
                    error: saved.error,
                    ..none
                };
            }
            _ => {}
        }
    }
    match std::fs::metadata(zip_path(state, root)) {
        Ok(meta) => Report {
            status: "ready",
            bytes: Some(meta.len()),
            made_ms: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64),
            ..none
        },
        Err(_) => none,
    }
}

// ---------------------------------------------------------------------------------------------
// Writing the zip

/// One file for the zip: its path inside it, its bytes, and its share of the memory budget - held
/// until the bytes are written, then given back.
type Entry = (String, Vec<u8>, tokio::sync::OwnedSemaphorePermit);

/// The most an export holds in memory on its way into the zip, in KiB (2026-10-09: a large account's
/// export was killed for memory on a server, its writer's queue holding sixteen files - each as
/// large as an upload may be). A file waits for room; one larger than the whole budget takes all of
/// it, alone.
const BUDGET_KIB: u32 = 64 * 1024;

/// The zip's own thread: every entry that comes down the channel, deflated, until the channel
/// closes. Finished - the sender's `true` - it is renamed into place; dropped, it is thrown away.
fn writer(
    partial: PathBuf,
    final_path: PathBuf,
    mut entries: tokio::sync::mpsc::Receiver<Entry>,
    finished: std::sync::mpsc::Receiver<bool>,
) -> Result<()> {
    // Owner-only: the zip is the whole persona, decrypted (POLISH_AUDIT item 10).
    let file = crate::keystore::create_private(&partial)
        .with_context(|| format!("creating {}", partial.display()))?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(file));
    // Stored, not deflated, for what is already compressed: pictures, video and sound.
    let compressed =
        |name: &str| [".avif", ".png", ".webm", ".opus"].iter().any(|ext| name.ends_with(ext));
    let outcome = (|| -> Result<()> {
        while let Some((name, bytes, share)) = entries.blocking_recv() {
            let method = if compressed(&name) {
                zip::CompressionMethod::Stored
            } else {
                zip::CompressionMethod::Deflated
            };
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(method)
                .large_file(bytes.len() as u64 >= u32::MAX as u64);
            zip.start_file(name.as_str(), options).context("starting a file in the zip")?;
            zip.write_all(&bytes).context("writing a file into the zip")?;
            drop(bytes);
            drop(share);
        }
        Ok(())
    })();
    let whole = matches!(finished.recv(), Ok(true));
    match (outcome, whole) {
        (Ok(()), true) => {
            zip.finish().context("finishing the zip")?.flush().context("flushing the zip")?;
            std::fs::rename(&partial, &final_path)
                .with_context(|| format!("moving {} into place", final_path.display()))?;
            Ok(())
        }
        (outcome, _) => {
            drop(zip);
            let _ = std::fs::remove_file(&partial);
            outcome.and_then(|()| Err(anyhow::anyhow!("the export was cancelled")))
        }
    }
}

/// Build one persona's export. Everything is read through the agented store, the way background
/// passes read (the person who asked was checked at the door).
async fn run(state: &AppState, root: &str, generation: u64, choice: Choice) -> Result<()> {
    std::fs::create_dir_all(exports_dir(state)).context("making the exports directory")?;
    let final_path = zip_path(state, root);
    let partial = exports_dir(state).join(format!("{root}.{generation}.partial"));
    // What waits is held to a budget in bytes (`BUDGET_KIB`), not a count: a count of large
    // videos is no limit at all.
    let (send, entries) = tokio::sync::mpsc::channel::<Entry>(64);
    let (say_finished, finished) = std::sync::mpsc::channel::<bool>();
    let thread =
        tokio::task::spawn_blocking(move || writer(partial, final_path, entries, finished));

    let built = build(state, root, generation, choice, &send).await;
    drop(send);
    let _ = say_finished.send(built.is_ok());
    let written = thread.await.context("the zip's thread")?;
    built.and(written)
}

/// The files of one export, sent to the writer as they are made: the channel holds a few files,
/// and a send waits while the writer compresses. Each is noted for the manifest as it goes.
struct Out<'a> {
    send: &'a tokio::sync::mpsc::Sender<Entry>,
    manifest: Vec<serde_json::Value>,
    budget: Arc<tokio::sync::Semaphore>,
}

impl Out<'_> {
    /// A file that is no document's: the profile, the ledger, a chat.
    async fn put(&mut self, path: String, bytes: Vec<u8>) -> Result<()> {
        self.note(&path, &bytes, None);
        self.send(path, bytes).await
    }

    /// One of a document's renderings: the manifest says whose, and which version.
    async fn put_doc(&mut self, path: String, bytes: Vec<u8>, meta: &Meta) -> Result<()> {
        self.note(&path, &bytes, Some(meta));
        self.send(path, bytes).await
    }

    fn note(&mut self, path: &str, bytes: &[u8], meta: Option<&Meta>) {
        use sha2::Digest;
        let mut row = serde_json::json!({
            "path": path,
            "sha256": hex::encode(sha2::Sha256::digest(bytes)),
            "bytes": bytes.len(),
        });
        if let Some(meta) = meta {
            row["id"] = meta.id.clone().into();
            if let Some(head) = &meta.head {
                row["head"] = head.clone().into();
            }
        }
        self.manifest.push(row);
    }

    async fn send(&self, path: String, bytes: Vec<u8>) -> Result<()> {
        let kib =
            u32::try_from(bytes.len().div_ceil(1024)).unwrap_or(u32::MAX).clamp(1, BUDGET_KIB);
        let share = self
            .budget
            .clone()
            .acquire_many_owned(kib)
            .await
            .map_err(|_| anyhow::anyhow!("the export's budget closed"))?;
        self.send
            .send((path, bytes, share))
            .await
            .map_err(|_| anyhow::anyhow!("the zip's thread stopped"))
    }
}

async fn build(
    state: &AppState,
    root: &str,
    generation: u64,
    choice: Choice,
    send: &tokio::sync::mpsc::Sender<Entry>,
) -> Result<()> {
    let data = crate::record::store::open_agented(state, root)
        .await
        .map_err(|e| anyhow::anyhow!("opening the persona: {e}"))?;
    let ae = |e: AppError| anyhow::anyhow!("{e}");
    let mut out = Out {
        send,
        manifest: Vec::new(),
        budget: Arc::new(tokio::sync::Semaphore::new(BUDGET_KIB as usize)),
    };
    let mut missing: Vec<String> = Vec::new();

    let (all_heads, _) = data.documents().summaries().await.map_err(ae)?;
    // Only the kinds asked for (`Choice`): a part left out is not read at all.
    let heads: Vec<_> =
        all_heads.iter().filter(|h| choice.takes(Format::from_wire(h.format))).collect();
    let buckets = data.buckets().all().await.map_err(ae)?;
    let annotations: HashMap<String, (BTreeMap<String, String>, Vec<String>)> = data
        .annotations()
        .all()
        .await
        .map_err(ae)?
        .into_iter()
        .map(|a| (a.doc_id, (a.fields, a.tags)))
        .collect();
    let (sections, others) = notebook_sections(&data, root).await?;
    let claimed = data.annotations().notes_claiming().await.map_err(ae)?;
    let posts = if choice.public { public_posts(&data).await? } else { Vec::new() };
    // Each published book's notebook, by the book's id: a page says which book it is a page of,
    // so an import can publish the notebook as a book again rather than every page on its own.
    let (book_facts, _) = data.private_registers(crate::books::BOOKS_KV).all().await.map_err(ae)?;
    let book_notebooks: HashMap<String, String> = book_facts
        .into_iter()
        .filter_map(|r| {
            let facts = serde_json::from_str::<serde_json::Value>(&r.value).ok()?;
            Some((facts.get("published_as_book")?.as_str()?.to_string(), r.key))
        })
        .collect();
    // Every document, every post, and the six files after them (profile, lists, contacts, ledger,
    // chats, README).
    const AFTER: usize = 6;
    let total = heads.len() + posts.len() + AFTER;
    let step = |done: usize| Status::Running { phase: "writing", done, total };
    state.exports.set(state, root, generation, step(0));

    // The private side: every note, in each of its notebooks, at its place in the notebook's tree.
    let mut paths_of: HashMap<[u8; 16], String> = HashMap::new();
    // Each sound written, for the playlists: where it is, what it says it is, how long it plays.
    let mut songs: HashMap<[u8; 16], Song> = HashMap::new();
    for (done, head) in heads.iter().enumerate() {
        let format = Format::from_wire(head.format);
        let id = hex::encode(head.doc_id);
        let (fields, tags) = annotations.get(&id).cloned().unwrap_or_default();
        let in_buckets = buckets.get(&head.doc_id).cloned().unwrap_or_default();
        let meta = Meta {
            id: id.clone(),
            head: Some(hex::encode(head.head)),
            title: head.title.clone(),
            format,
            created_ms: head.genesis_ms,
            updated_ms: head.head_ms,
            tags,
            buckets: in_buckets.clone(),
            fields,
        };
        let Some(body) = data.documents().blob(head.file_hash).await.map_err(ae)? else {
            missing.push(format!("{} ({id})", display_title(&head.title)));
            continue;
        };
        let stem = stem(&head.title, &head.doc_id);
        let dirs: Vec<String> = if in_buckets.is_empty() {
            vec!["private/unfiled".to_string()]
        } else {
            in_buckets
                .iter()
                .map(|b| {
                    let mut dir = format!("private/buckets/{}", file_name(b));
                    for section in sections.get(&(b.clone(), head.doc_id)).into_iter().flatten() {
                        dir.push('/');
                        dir.push_str(&file_name(section));
                    }
                    dir
                })
                .collect()
        };
        // A drawing's picture beside its strokes (2026-10-09, drawing_paint.rs): painted once, at
        // twice its size - the browser's own download's backing - so it opens anywhere.
        let picture = if format == Format::Drawing {
            let width = crate::drawing_paint::twice_its_width(&crate::drawing::read(&body));
            crate::drawing_paint::png(&data, &body, Some(width)).await
        } else {
            None
        };
        // A picture, video or sound is the largest thing an export carries: written as it is, and
        // moved rather than copied into the last of its folders.
        if let Some(ext) = media_ext(format) {
            let mut body = Some(body);
            for (k, dir) in dirs.iter().enumerate() {
                let at = format!("{dir}/{stem}");
                paths_of.entry(head.doc_id).or_insert_with(|| at.clone());
                let bytes = if k + 1 == dirs.len() {
                    body.take().unwrap_or_default()
                } else {
                    body.as_ref().cloned().unwrap_or_default()
                };
                out.put_doc(format!("{at}.{ext}"), bytes, &meta).await?;
                out.put_doc(format!("{at}.{ext}.yml"), front_matter(&meta).into_bytes(), &meta)
                    .await?;
                if format == Format::OggOpus {
                    let said = |key: &str| {
                        meta.fields.get(key).map(|v| v.trim().to_string()).unwrap_or_default()
                    };
                    songs.entry(head.doc_id).or_insert_with(|| Song {
                        path: format!("{at}.{ext}"),
                        title: match said("track") {
                            t if !t.is_empty() => t,
                            _ => display_title(&head.title),
                        },
                        artist: said("artist"),
                        seconds: head.duration_ms.map(|ms| ms.div_ceil(1000)),
                    });
                }
            }
            state.exports.set(state, root, generation, step(done + 1));
            continue;
        }
        for dir in &dirs {
            let at = format!("{dir}/{stem}");
            paths_of.entry(head.doc_id).or_insert_with(|| at.clone());
            for (path, bytes) in render(&at, &meta, &body) {
                out.put_doc(path, bytes, &meta).await?;
            }
            if let Some(png) = &picture {
                out.put_doc(format!("{at}.horsedrawing.png"), png.clone(), &meta).await?;
            }
        }
        state.exports.set(state, root, generation, step(done + 1));
    }

    // The public side: what the persona published, opened, under the notebook of its note.
    for (i, post) in posts.iter().enumerate() {
        let id = hex::encode(post.doc_id);
        let note = claimed.get(&post.doc_id);
        let note_head = note.and_then(|n| all_heads.iter().find(|h| &h.doc_id == n));
        let title = note_head.map(|h| h.title.clone()).unwrap_or_else(|| post.title.clone());
        let Some((post_head, body)) = post_body(state, root, &data, post).await? else {
            missing.push(format!("{} (post {id})", display_title(&title)));
            continue;
        };
        let note_buckets = note.and_then(|n| buckets.get(n)).cloned().unwrap_or_default();
        let mut fields = BTreeMap::new();
        if post.trusted_only {
            fields.insert("trusted_only".to_string(), "true".to_string());
        }
        if let Some(n) = note {
            fields.insert("published_from".to_string(), hex::encode(n));
        }
        if let Some((author, doc)) = &post.reply_to {
            fields.insert("reply_to".to_string(), format!("{author}/{doc}"));
        }
        if let Some(book) = post.part_of.map(hex::encode) {
            if let Some(notebook) = book_notebooks.get(&book) {
                fields.insert("book".to_string(), notebook.clone());
            }
            fields.insert("part_of".to_string(), book);
        }
        let meta = Meta {
            id: id.clone(),
            head: Some(hex::encode(post_head)),
            title: title.clone(),
            format: Format::from_wire(post.format),
            created_ms: post.genesis_ms,
            updated_ms: post.head_ms,
            tags: Vec::new(),
            buckets: note_buckets.clone(),
            fields,
        };
        let stem = stem(&title, &post.doc_id);
        let dirs: Vec<String> = if note_buckets.is_empty() {
            vec!["public/unfiled".to_string()]
        } else {
            note_buckets.iter().map(|b| format!("public/buckets/{}", file_name(b))).collect()
        };
        for dir in &dirs {
            for (path, bytes) in render(&format!("{dir}/{stem}"), &meta, &body) {
                out.put_doc(path, bytes, &meta).await?;
            }
        }
        state.exports.set(state, root, generation, step(heads.len() + i + 1));
    }

    let base = heads.len() + posts.len();
    if choice.public {
        profile(state, &data, &mut out).await?;
    }
    state.exports.set(state, root, generation, step(base + 1));
    // The lists name files, so they go wherever any private file does; a mixtape is also written
    // as a playlist any player reads, beside the sounds it names.
    if choice.private || choice.audio || choice.images {
        taxonomies_file(&others, &paths_of, &mut out).await?;
    }
    if choice.audio {
        playlists(&others, &songs, &mut out).await?;
    }
    state.exports.set(state, root, generation, step(base + 2));
    if choice.private {
        contacts_file(state, &data, &mut out).await?;
    }
    state.exports.set(state, root, generation, step(base + 3));
    if choice.private {
        bank_file(&data, &mut out).await?;
    }
    state.exports.set(state, root, generation, step(base + 4));
    if choice.private {
        chat_files(state, &data, root, &mut out).await?;
    }
    state.exports.set(state, root, generation, step(base + 5));
    readme(state, root, &missing, choice, &mut out).await?;
    state.exports.set(state, root, generation, step(base + AFTER));
    manifest(root, out).await
}

/// `manifest.json`, last: every file in the zip with its SHA-256 and size, and - for a document's
/// renderings - its id and the version exported. What an import reads to know a file, and what
/// `shasum -a 256` checks a file against.
async fn manifest(root: &str, out: Out<'_>) -> Result<()> {
    let body = serde_json::json!({
        "format": "hdt2-export",
        "version": 1,
        "persona": root,
        "made": iso(crate::clock::now_ms()),
        "files": out.manifest,
    });
    let bytes = serde_json::to_vec_pretty(&body).context("writing the manifest")?;
    out.send("manifest.json".to_string(), bytes).await
}

// ---------------------------------------------------------------------------------------------
// Where things go

/// Each (notebook, note) with the section path inside the notebook's tree (`wiki:<bucket>`), and
/// every other list - the taxonomies that are not a notebook's own - for `taxonomies.yml`.
async fn notebook_sections(
    data: &crate::record::store::Store,
    root: &str,
) -> Result<(HashMap<(String, [u8; 16]), Vec<String>>, Vec<crate::record::store::TaxonomyNode>)> {
    let ae = |e: AppError| anyhow::anyhow!("{e}");
    let mut sections = HashMap::new();
    let mut in_a_notebook: BTreeSet<[u8; 16]> = BTreeSet::new();
    let mut others = Vec::new();
    let all = data.taxonomies().all().await.map_err(ae)?;
    for tax in &all {
        let Some(bucket) = tax.title.strip_prefix("wiki:") else { continue };
        let tree = data.taxonomies().tree(&tax.taxonomy_id).await.map_err(ae)?;
        in_a_notebook.insert(tax.taxonomy_id);
        walk(&tree, bucket, &mut Vec::new(), root, &mut sections, &mut in_a_notebook);
    }
    for tax in &all {
        if !in_a_notebook.contains(&tax.taxonomy_id) {
            others.push(data.taxonomies().tree(&tax.taxonomy_id).await.map_err(ae)?);
        }
    }
    Ok((sections, others))
}

fn walk(
    node: &crate::record::store::TaxonomyNode,
    bucket: &str,
    path: &mut Vec<String>,
    root: &str,
    sections: &mut HashMap<(String, [u8; 16]), Vec<String>>,
    seen: &mut BTreeSet<[u8; 16]>,
) {
    for member in node.members.iter().flatten() {
        match &member.taxonomy {
            Some(section) => {
                seen.insert(section.taxonomy_id);
                path.push(display_title(&section.title));
                walk(section, bucket, path, root, sections, seen);
                path.pop();
            }
            None if hex::encode(member.root) == root => {
                sections.entry((bucket.to_string(), member.doc_id)).or_insert_with(|| path.clone());
            }
            None => {}
        }
    }
}

/// A note's file name without its extension: its title made safe, then the first eight hex of its
/// id - two notes called "untitled" never collide, and a file leads back to its document.
fn stem(title: &str, doc_id: &[u8; 16]) -> String {
    format!("{}--{}", file_name(&display_title(title)), &hex::encode(doc_id)[..8])
}

pub(crate) fn display_title(title: &str) -> String {
    let t = title.trim();
    if t.is_empty() {
        "untitled".to_string()
    } else {
        t.to_string()
    }
}

/// A name safe as one path segment on every system a zip opens on: no separators, no characters
/// Windows refuses, no leading dot, and not too long.
pub(crate) fn file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    let cut: String = cleaned.chars().take(80).collect();
    let cut = cut.trim_end_matches(['.', ' ']).to_string();
    if cut.is_empty() {
        "untitled".to_string()
    } else {
        cut
    }
}

// ---------------------------------------------------------------------------------------------
// The renderings

/// What a note's renderings say about it, besides its words.
pub(crate) struct Meta {
    pub(crate) id: String,
    /// The version exported, hex: the document's display head (plans/EXPORT.md - cheap now, and
    /// what an import that ever wants more than "additive" would anchor on).
    pub(crate) head: Option<String>,
    pub(crate) title: String,
    pub(crate) format: Format,
    pub(crate) created_ms: i64,
    pub(crate) updated_ms: i64,
    pub(crate) tags: Vec<String>,
    pub(crate) buckets: Vec<String>,
    /// Its annotation fields, bookkeeping still in: [`Meta::pairs`] drops it.
    pub(crate) fields: BTreeMap<String, String>,
}

impl Meta {
    /// The metadata as ordered key/value pairs - the same in `:::meta` and in front matter.
    fn pairs(&self) -> Vec<(String, MetaValue)> {
        let mut out = vec![
            ("id".to_string(), MetaValue::One(self.id.clone())),
            ("title".to_string(), MetaValue::One(display_title(&self.title))),
            ("format".to_string(), MetaValue::One(self.format.as_str().to_string())),
            ("created".to_string(), MetaValue::One(iso(self.created_ms))),
            ("updated".to_string(), MetaValue::One(iso(self.updated_ms))),
        ];
        if let Some(head) = &self.head {
            out.insert(1, ("head".to_string(), MetaValue::One(head.clone())));
        }
        if !self.tags.is_empty() {
            out.push(("tags".to_string(), MetaValue::Many(self.tags.clone())));
        }
        if !self.buckets.is_empty() {
            out.push(("buckets".to_string(), MetaValue::Many(self.buckets.clone())));
        }
        for (k, v) in &self.fields {
            if !BOOKKEEPING.contains(&k.as_str()) && !out.iter().any(|(have, _)| have == k) {
                out.push((k.clone(), MetaValue::One(v.clone())));
            }
        }
        out
    }
}

enum MetaValue {
    One(String),
    Many(Vec<String>),
}

/// One rendering of a document: its path in the zip, and its bytes.
type Rendering = (String, Vec<u8>);

/// A note's files, at `at` (its folder and stem): every rendering its format has (ruling 1).
fn render(at: &str, meta: &Meta, body: &[u8]) -> Vec<Rendering> {
    let text = || String::from_utf8_lossy(body).into_owned();
    match meta.format {
        Format::Marquee | Format::Room => {
            let source = text();
            let markdown =
                marquee_markdown::to_markdown(&source).unwrap_or_else(|_| source.clone());
            vec![
                (format!("{at}.mq"), format!("{}\n\n{source}", meta_directive(meta)).into_bytes()),
                (format!("{at}.md"), markdown.clone().into_bytes()),
                (format!("{at}.yml.md"), format!("{}{markdown}", front_matter(meta)).into_bytes()),
            ]
        }
        Format::Plaintext => vec![
            (format!("{at}.txt"), body.to_vec()),
            (format!("{at}.yml.txt"), format!("{}{}", front_matter(meta), text()).into_bytes()),
        ],
        Format::Drawing => {
            vec![(
                format!("{at}.horsedrawing"),
                format!("{}{}\n", front_matter(meta), text()).into_bytes(),
            )]
        }
        Format::Avif | Format::Apng | Format::WebmAv1 | Format::OggOpus => {
            // (The build writes media itself, without this copy - `media_ext`; this is the
            // renderings' whole story, as the tests read it.)
            let ext = match meta.format {
                Format::Avif => "avif",
                Format::Apng => "png",
                Format::WebmAv1 => "webm",
                _ => "opus",
            };
            // The picture as it is, and what is known about it beside it.
            vec![
                (format!("{at}.{ext}"), body.to_vec()),
                (format!("{at}.{ext}.yml"), front_matter(meta).into_bytes()),
            ]
        }
        // A book is a published notebook, whose pages are posts of their own; a mixtape a
        // published list, whose songs are files of their own.
        Format::Book | Format::Mixtape => Vec::new(),
    }
}

/// The extension a picture, video or sound is written under, or `None` for anything else.
fn media_ext(format: Format) -> Option<&'static str> {
    match format {
        Format::Avif => Some("avif"),
        Format::Apng => Some("png"),
        Format::WebmAv1 => Some("webm"),
        Format::OggOpus => Some("opus"),
        _ => None,
    }
}

/// The `:::meta` directive (Marquee SPEC, Document metadata), written by the parser crate's own
/// serializer so every value is quoted as the parser reads it. A list is joined with commas, as
/// the spec's own `tags="…"` example does; a newline would end the directive's line, so it goes.
pub(crate) fn meta_directive(meta: &Meta) -> String {
    let attrs: marquee_parser::Attrs = meta
        .pairs()
        .into_iter()
        .map(|(k, v)| {
            let v = match v {
                MetaValue::One(v) => v,
                MetaValue::Many(vs) => vs.join(", "),
            };
            let v: String = v.replace(['\n', '\r'], " ").chars().take(2000).collect();
            (k, v)
        })
        .collect();
    marquee_parser::serialize(&marquee_parser::Node::Directive {
        name: "meta".to_string(),
        attrs,
        children: Vec::new(),
    })
}

/// YAML front matter. Every scalar is a JSON string - which YAML reads as a double-quoted
/// scalar - so no value can break the file, and no YAML library is needed to write it.
pub(crate) fn front_matter(meta: &Meta) -> String {
    let mut out = String::from("---\n");
    for (k, v) in meta.pairs() {
        out.push_str(&yaml_line(&k, &v));
    }
    out.push_str("---\n");
    out
}

fn yaml_line(key: &str, value: &MetaValue) -> String {
    let q = |s: &str| serde_json::Value::String(s.to_string()).to_string();
    match value {
        MetaValue::One(v) => format!("{}: {}\n", q(key), q(v)),
        MetaValue::Many(vs) => {
            format!("{}: [{}]\n", q(key), vs.iter().map(|v| q(v)).collect::<Vec<_>>().join(", "))
        }
    }
}

fn iso(ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok())
        .unwrap_or_else(|| ms.to_string())
}

// ---------------------------------------------------------------------------------------------
// Posts

/// Every post the persona published, text formats only - the media it published are its notes'
/// pictures, already written from the private side.
async fn public_posts(
    data: &crate::record::store::Store,
) -> Result<Vec<crate::record::documents::PublicDoc>> {
    every_page(SHELF_PAGE, |after| async move {
        crate::record::documents::public_docs(data.db(), after, SHELF_PAGE as i64)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    })
    .await
}

/// How many posts a page of the shelf brings.
const SHELF_PAGE: usize = 200;

/// Every page of the shelf, walked by its own key (2026-10-09). The shelf is ordered by the date a
/// post SHOWS - its display date, else when it was first said (`PublicDoc::display_ms`) - so that is
/// what the cursor must be. It was the first-said date, and on a page that ended at a backdated
/// post the next page asked for everything shown before NOW: the shelf again from near the top,
/// forever, until the kernel killed the node for memory (horsedrawingtycoon.com, Curtis's own
/// export). And should a cursor ever be wrong again, a page that brings nothing new ends the walk.
async fn every_page<F, Fut>(
    page: usize,
    mut fetch: F,
) -> Result<Vec<crate::record::documents::PublicDoc>>
where
    F: FnMut(Option<(i64, [u8; 16])>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<crate::record::documents::PublicDoc>>>,
{
    let mut all = Vec::new();
    let mut seen: std::collections::HashSet<[u8; 16]> = std::collections::HashSet::new();
    let mut after = None;
    loop {
        let got = fetch(after).await?;
        let Some(last) = got.last() else { break };
        after = Some((last.display_ms(), last.doc_id));
        let full = got.len() >= page;
        let before = all.len();
        for p in got {
            if seen.insert(p.doc_id) {
                all.push(p);
            }
        }
        if !full || all.len() == before {
            break;
        }
    }
    Ok(all)
}

/// A post's display head and its words, opened: a trusted-only post is sealed on the network, and
/// the author holds its key (postkeys.rs). `None` when the bytes or the key are not on this
/// computer.
async fn post_body(
    state: &AppState,
    root: &str,
    data: &crate::record::store::Store,
    post: &crate::record::documents::PublicDoc,
) -> Result<Option<([u8; 32], Vec<u8>)>> {
    let Some(head) = crate::record::documents::public_head(data.db(), &post.doc_id)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    else {
        return Ok(None);
    };
    let Some(bytes) = state.files.get_public(iroh_blobs::Hash::from_bytes(head.file_hash)).await?
    else {
        return Ok(None);
    };
    if !post.trusted_only {
        return Ok(Some((head.head, bytes)));
    }
    let key = crate::postkeys::lookup(&state.node_db, root, &hex::encode(post.doc_id)).await?;
    Ok(key.and_then(|k| crate::record::private::open_post_body(&bytes, &k)).map(|b| (head.head, b)))
}

// ---------------------------------------------------------------------------------------------
// The rest of the persona

async fn profile(
    state: &AppState,
    data: &crate::record::store::Store,
    out: &mut Out<'_>,
) -> Result<()> {
    let fields = data.profile().all().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut yaml = String::new();
    for f in &fields {
        if f.field == "avatar" || f.field == "banner" {
            if let Some((ext, bytes)) = public_picture(state, data, &f.value).await? {
                let name = format!("{}.{ext}", f.field);
                yaml.push_str(&yaml_line(&f.field, &MetaValue::One(name.clone())));
                out.put(format!("public/{name}"), bytes).await?;
            }
            continue;
        }
        yaml.push_str(&yaml_line(&f.field, &MetaValue::One(f.value.clone())));
    }
    out.put("public/profile.yml".to_string(), yaml.into_bytes()).await
}

/// A profile picture's bytes, by its public doc id.
async fn public_picture(
    state: &AppState,
    data: &crate::record::store::Store,
    doc_hex: &str,
) -> Result<Option<(&'static str, Vec<u8>)>> {
    let Some(doc) = hex::decode(doc_hex).ok().and_then(|b| <[u8; 16]>::try_from(b).ok()) else {
        return Ok(None);
    };
    let Some(head) = crate::record::documents::public_head(data.db(), &doc)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
    else {
        return Ok(None);
    };
    let ext = match Format::from_wire(head.format) {
        Format::Apng => "png",
        Format::WebmAv1 => "webm",
        _ => "avif",
    };
    Ok(state
        .files
        .get_public(iroh_blobs::Hash::from_bytes(head.file_hash))
        .await?
        .map(|b| (ext, b)))
}

/// The lists that are not a notebook's own tree, each with its members - the exported path of a
/// note of this persona's, or the reference of someone else's.
async fn taxonomies_file(
    others: &[crate::record::store::TaxonomyNode],
    paths_of: &HashMap<[u8; 16], String>,
    out: &mut Out<'_>,
) -> Result<()> {
    if others.is_empty() {
        return Ok(());
    }
    let q = |s: &str| serde_json::Value::String(s.to_string()).to_string();
    let mut yaml = String::new();
    for tax in others {
        yaml.push_str(&format!("- title: {}\n  members:\n", q(&display_title(&tax.title))));
        for m in tax.members.iter().flatten() {
            let said = match (&m.taxonomy, paths_of.get(&m.doc_id)) {
                (Some(t), _) => format!("list: {}", display_title(&t.title)),
                (None, Some(path)) => path.clone(),
                (None, None) => format!("{}/{}", hex::encode(m.root), hex::encode(m.doc_id)),
            };
            yaml.push_str(&format!("    - {}\n", q(&said)));
        }
    }
    out.put("private/taxonomies.yml".to_string(), yaml.into_bytes()).await
}

/// A sound in the export, as a playlist names it.
struct Song {
    /// Its path in the zip, from the top.
    path: String,
    title: String,
    artist: String,
    seconds: Option<u64>,
}

/// One line of a playlist may not break it: a title is a single line.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Each mixtape as a playlist any player reads (Curtis, 2026-11-23: "While mixtapes live as
/// taxonomies, also export them as playlists that any reader could read"): `playlists/<name>.m3u8`,
/// extended M3U in UTF-8 - a line of length, artist and title, then the file, by its path from the
/// playlist. A song that isn't in this export - somebody else's, or one not on this computer - is a
/// comment, so the list still says what stood where. The app's own import reads the lists file
/// (`taxonomies_file`), not these.
async fn playlists(
    others: &[crate::record::store::TaxonomyNode],
    songs: &HashMap<[u8; 16], Song>,
    out: &mut Out<'_>,
) -> Result<()> {
    let mut used: std::collections::HashSet<String> = Default::default();
    for tax in others {
        let Some(name) = tax.title.strip_prefix(crate::amp::MIXTAPE) else { continue };
        let name = display_title(name);
        let mut text = format!("#EXTM3U\n#PLAYLIST:{}\n", one_line(&name));
        for m in tax.members.iter().flatten().filter(|m| m.taxonomy.is_none()) {
            match songs.get(&m.doc_id) {
                Some(song) => {
                    let secs = song.seconds.map_or("-1".to_string(), |s| s.to_string());
                    let said = if song.artist.is_empty() {
                        one_line(&song.title)
                    } else {
                        format!("{} - {}", one_line(&song.artist), one_line(&song.title))
                    };
                    text.push_str(&format!("#EXTINF:{secs},{said}\n../{}\n", song.path));
                }
                None => text.push_str(&format!(
                    "# not in this export: {}/{}\n",
                    hex::encode(m.root),
                    hex::encode(m.doc_id)
                )),
            }
        }
        // Two mixtapes of one name are two files.
        let mut file = file_name(&name);
        let mut n = 2;
        while !used.insert(file.to_lowercase()) {
            file = format!("{} ({n})", file_name(&name));
            n += 1;
        }
        out.put(format!("playlists/{file}.m3u8"), text.into_bytes()).await?;
    }
    Ok(())
}

/// Who the persona knows: each contact by name where this computer knows it, and every fact the
/// persona keeps about them (trust, interest, tags, notes).
async fn contacts_file(
    state: &AppState,
    data: &crate::record::store::Store,
    out: &mut Out<'_>,
) -> Result<()> {
    let contacts = data.contacts().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let roots: Vec<String> = contacts.iter().map(|(r, _)| r.clone()).collect();
    let names = crate::profiles::bylines(&state.node_db, &roots).await?;
    let q = |s: &str| serde_json::Value::String(s.to_string()).to_string();
    let mut yaml = String::new();
    for (root, facts) in &contacts {
        yaml.push_str(&format!("- root: {}\n", q(root)));
        if let Some(name) = names.get(root).and_then(|b| b.name.as_deref()) {
            yaml.push_str(&format!("  name: {}\n", q(name)));
        }
        for (k, v) in facts {
            yaml.push_str(&format!("  {}: {}\n", q(k), q(v)));
        }
    }
    out.put("private/contacts.yml".to_string(), yaml.into_bytes()).await
}

/// Every line of the persona's ledger (bank.rs), oldest first, amounts in HorseBucks.
async fn bank_file(data: &crate::record::store::Store, out: &mut Out<'_>) -> Result<()> {
    let rows = crate::bank::all_lines(data).await.context("reading the ledger")?;
    let q = |s: &str| serde_json::Value::String(s.to_string()).to_string();
    let mut yaml = String::new();
    for (kind, source, pennies, at_ms, detail) in rows {
        yaml.push_str(&format!(
            "- at: {}\n  kind: {}\n  source: {}\n  horsebucks: {}\n  detail: {}\n",
            q(&iso(at_ms)),
            q(&kind),
            q(&source),
            q(&crate::bank::horsebucks(&pennies)),
            q(&detail),
        ));
    }
    out.put("private/bank.yml".to_string(), yaml.into_bytes()).await
}

/// Each room the persona is in, as this computer holds it: a line per message, oldest first.
async fn chat_files(
    state: &AppState,
    data: &crate::record::store::Store,
    root: &str,
    out: &mut Out<'_>,
) -> Result<()> {
    let rooms = crate::identity::routes::chat_rooms_with_seen(state, data, root)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Every room's lines gathered a few at once (net::race::each, 2026-10-31) - a room's older
    // pages can be asked of its creator's node, and the export used to wait on each room's in
    // turn - then written in the rooms' own order, so the zip comes out the same every time.
    let rooms: Vec<(usize, String, String, [u8; 16])> = rooms
        .into_iter()
        .enumerate()
        .filter_map(|(i, (author, doc_hex, _))| {
            let doc = hex::decode(&doc_hex).ok().and_then(|b| <[u8; 16]>::try_from(b).ok())?;
            Some((i, author, doc_hex, doc))
        })
        .collect();
    let viewer = root.to_string();
    let mut gathered =
        crate::net::race::each(rooms, crate::net::race::AT_ONCE, |(_, author, _, doc)| {
            let (state, viewer, author, doc) =
                (state.clone(), viewer.clone(), author.clone(), *doc);
            async move {
                let mut lines = Vec::new();
                let mut before = None;
                loop {
                    let (page, _, more, _) = crate::chat::history(
                        &state, &viewer, &author, &doc, before, CHAT_PAGE, None,
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                    let Some(oldest) = page.iter().map(|m| m.said_ms).min() else { break };
                    before = Some(oldest);
                    lines.extend(page);
                    if !more {
                        break;
                    }
                }
                anyhow::Ok(lines)
            }
        })
        .await;
    gathered.sort_by_key(|((i, ..), _)| *i);
    for ((_, author, doc_hex, _), lines) in gathered {
        let mut lines = lines?;
        if lines.is_empty() {
            continue;
        }
        lines.sort_by_key(|m| m.said_ms);
        let mut text = String::new();
        for m in &lines {
            let who = m.speaker_name.clone().unwrap_or_else(|| m.speaker[..8].to_string());
            let said = match (&m.notice, &m.words) {
                (Some(notice), _) => format!("({notice})"),
                (None, Some(words)) => words.clone(),
                (None, None) => "(sealed words this computer cannot open)".to_string(),
            };
            text.push_str(&format!("[{}] {who}: {said}\n", iso(m.said_ms)));
        }
        let name = crate::attention::room_name(state, &author, &doc_hex).await;
        let path = format!("private/chat/{}--{}.txt", file_name(&name), &doc_hex[..8]);
        out.put(path, text.into_bytes()).await?;
    }
    Ok(())
}

async fn readme(
    state: &AppState,
    root: &str,
    missing: &[String],
    choice: Choice,
    out: &mut Out<'_>,
) -> Result<()> {
    let name = crate::profiles::bylines(&state.node_db, &[root.to_string()])
        .await?
        .get(root)
        .and_then(|b| b.name.clone())
        .unwrap_or_else(|| root[..8].to_string());
    let mut text = format!(
        "Horse Drawing Tycoon 2 - an export of {name}, made {}.\n\n\
         public/   what you published: your posts (opened, even the trusted-only ones), and your profile.\n\
         private/  everything else: your notes, drawings and pictures by notebook and section,\n\
         \x20         your contacts, your chats as this computer holds them, and your bank ledger.\n\n\
         Every Marquee note is here three ways: .mq (Marquee, its details in a :::meta line at the top),\n\
         .md (Markdown, words only) and .yml.md (Markdown under a YAML header of its details).\n\
         Plain notes are .txt and .yml.txt; drawings are .horsedrawing (a YAML header, then the strokes),\n\
         \x20with a .horsedrawing.png of the picture beside each.\n\
         Pictures, video and sound are as they were stored, each with a .yml of its details beside it.\n\n\
         manifest.json lists every file with its SHA-256, and each note's id and the version exported.\n\n\
         playlists/ holds each mixtape as an .m3u8 playlist, for any music player.\n\n\
         No keys are in this file: it is your words and pictures, not the means to be you.\n",
        iso(crate::clock::now_ms()),
    );
    if choice != Choice::default() {
        let part = |on: bool, name: &str| format!("  [{}] {name}\n", if on { "x" } else { " " });
        text.push_str("\nThis export was asked for in part:\n");
        text.push_str(&part(choice.public, "public posts"));
        text.push_str(&part(choice.private, "private documents"));
        text.push_str(&part(choice.audio, "audio"));
        text.push_str(&part(choice.images, "images and video"));
    }
    if !missing.is_empty() {
        text.push_str(
            "\nNot on this computer yet, so not in this export (try again once it has synced):\n",
        );
        for m in missing {
            text.push_str(&format!("  - {m}\n"));
        }
    }
    out.put("README.txt".to_string(), text.into_bytes()).await
}

// ---------------------------------------------------------------------------------------------
// The doors

/// The persona's own signed-in account, or nobody.
async fn owner(state: &AppState, session: &Session, root: &str) -> Result<(), AppError> {
    crate::record::store::open(state, &session.account.id, root).await.map(|_| ())
}

/// POST `/api/identity/{root}/export` - start an export, replacing any before it.
///
/// The body, when there is one, says what to take (`Choice`); none is everything, and nothing at
/// all is refused.
pub async fn start_handler(
    session: Session,
    State(state): State<AppState>,
    UrlPath(root): UrlPath<String>,
    body: axum::body::Bytes,
) -> Result<Json<Report>, AppError> {
    owner(&state, &session, &root).await?;
    let choice = if body.iter().all(u8::is_ascii_whitespace) {
        Choice::default()
    } else {
        serde_json::from_slice::<Choice>(&body).map_err(|_| {
            AppError::BadRequest(crate::msg!(
                "export.bad-choice",
                "that isn't a choice of what to export"
            ))
        })?
    };
    if !(choice.public || choice.private || choice.audio || choice.images) {
        return Err(AppError::BadRequest(crate::msg!(
            "export.nothing-chosen",
            "choose something to export"
        )));
    }
    Ok(Json(start(&state, &root, choice)))
}

/// GET `/api/identity/{root}/export` - where the export stands.
pub async fn report_handler(
    session: Session,
    State(state): State<AppState>,
    UrlPath(root): UrlPath<String>,
) -> Result<Json<Report>, AppError> {
    owner(&state, &session, &root).await?;
    Ok(Json(report(&state, &root)))
}

/// GET `/api/identity/{root}/export/download` - the finished zip, streamed.
pub async fn download_handler(
    session: Session,
    State(state): State<AppState>,
    UrlPath(root): UrlPath<String>,
) -> Result<impl IntoResponse, AppError> {
    owner(&state, &session, &root).await?;
    let path = zip_path(&state, &root);
    let file = tokio::fs::File::open(&path).await.map_err(|_| {
        AppError::NotFound(crate::msg!("export.no-export-yet", "no export is ready yet"))
    })?;
    let bytes = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let persona = crate::profiles::bylines(&state.node_db, std::slice::from_ref(&root))
        .await
        .map_err(AppError::Internal)?
        .get(&root)
        .and_then(|b| b.name.clone());
    let name = download_name(persona.as_deref(), &root);
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/zip".to_string()),
            (axum::http::header::CONTENT_LENGTH, bytes.to_string()),
            (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
        ],
        body,
    ))
}

/// The zip's name as it downloads (Curtis, 2026-10-09): `hdt2-<persona's name>-<first 8 hex>.zip`,
/// the name lowercased and cut to letters, digits and single hyphens - plain ASCII, so the
/// header needs no quoting - and just `hdt2-<hex>.zip` when nothing of the name survives.
fn download_name(persona: Option<&str>, root: &str) -> String {
    let mut slug = String::new();
    for c in persona.unwrap_or("").chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.chars().take(40).collect();
    let slug = slug.trim_end_matches('-');
    let hash = &root[..8.min(root.len())];
    if slug.is_empty() {
        format!("hdt2-{hash}.zip")
    } else {
        format!("hdt2-{slug}-{hash}.zip")
    }
}

/// POST `/api/identity/{root}/export/reveal` - the desktop app shows the zip in the file manager:
/// it is already on the person's own disk, and a webview downloads nothing.
pub async fn reveal_handler(
    session: Session,
    State(state): State<AppState>,
    UrlPath(root): UrlPath<String>,
) -> Result<StatusCode, AppError> {
    owner(&state, &session, &root).await?;
    let path = zip_path(&state, &root);
    if !path.is_file() {
        return Err(AppError::NotFound(crate::msg!(
            "export.no-export-yet",
            "no export is ready yet"
        )));
    }
    if !crate::registration::is_device(&state)
        || !state.shell.ask(crate::shell::ShellRequest::Reveal { path })
    {
        return Err(AppError::NotFound(crate::msg!(
            "backup.only-the-desktop-app-shows-files",
            "only the desktop app can show a file on this computer"
        )));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(format: Format) -> Meta {
        let mut fields = BTreeMap::new();
        fields.insert("display_date".to_string(), "2015-07-31".to_string());
        fields.insert(crate::record::store::TRUSTED_KEY.to_string(), "secret".to_string());
        Meta {
            id: "0123456789abcdef0123456789abcdef".to_string(),
            head: Some("ab".repeat(32)),
            title: "A \"quoted\" horse".to_string(),
            format,
            created_ms: 0,
            updated_ms: 1_000,
            tags: vec!["horses".to_string(), "with, commas".to_string()],
            buckets: vec!["Stable".to_string()],
            fields,
        }
    }

    /// A Marquee note is three files, and its `.mq` carries its details as a `:::meta` the parser
    /// reads back - title quotes and all - with no sealing key among them (ruling 3).
    #[test]
    fn a_marquee_note_is_mq_md_and_yml_md() {
        let files = render("private/x/note", &meta(Format::Marquee), b"Hello **horse**");
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["private/x/note.mq", "private/x/note.md", "private/x/note.yml.md"]);
        let mq = String::from_utf8(files[0].1.clone()).unwrap();
        let parsed = marquee_parser::parse(&mq).unwrap();
        let marquee_parser::Node::Document { children, .. } = parsed else { panic!("a document") };
        let Some(marquee_parser::Node::Directive { name, attrs, .. }) = children.first() else {
            panic!("the meta directive leads: {mq}")
        };
        assert_eq!(name, "meta");
        assert_eq!(attrs.get("title").map(String::as_str), Some("A \"quoted\" horse"));
        assert_eq!(attrs.get("created").map(String::as_str), Some("1970-01-01T00:00:00Z"));
        assert_eq!(attrs.get("display_date").map(String::as_str), Some("2015-07-31"));
        assert_eq!(attrs.get("head").map(String::as_str), Some("ab".repeat(32).as_str()));
        assert!(!mq.contains("secret"), "no sealing key in the export");
        let md = String::from_utf8(files[1].1.clone()).unwrap();
        assert!(md.contains("**horse**") && !md.contains("title"), "words only: {md}");
        let yml = String::from_utf8(files[2].1.clone()).unwrap();
        assert!(yml.starts_with("---\n\"id\": \"0123"), "{yml}");
        assert!(yml.contains(&format!("\"head\": \"{}\"", "ab".repeat(32))), "{yml}");
        assert!(yml.contains("\"tags\": [\"horses\", \"with, commas\"]"), "{yml}");
        assert!(!yml.contains("secret"));
    }

    #[test]
    fn plaintext_drawing_and_media_have_their_own_shapes() {
        let txt = render("p/n", &meta(Format::Plaintext), b"just words");
        assert_eq!(txt[0], ("p/n.txt".to_string(), b"just words".to_vec()));
        assert!(String::from_utf8_lossy(&txt[1].1).ends_with("---\njust words"));
        let drawing = render("p/d", &meta(Format::Drawing), b"{\"v\":1}");
        assert_eq!(drawing.len(), 1);
        assert_eq!(drawing[0].0, "p/d.horsedrawing");
        assert!(String::from_utf8_lossy(&drawing[0].1).ends_with("---\n{\"v\":1}\n"));
        let picture = render("p/i", &meta(Format::Apng), b"\x89PNG");
        assert_eq!(picture[0], ("p/i.png".to_string(), b"\x89PNG".to_vec()));
        assert_eq!(picture[1].0, "p/i.png.yml");
        assert!(render("p/b", &meta(Format::Book), b"{}").is_empty());
    }

    #[test]
    fn names_are_safe_and_never_collide() {
        assert_eq!(file_name("a/b\\c:d*e?f\"g<h>i|j"), "a-b-c-d-e-f-g-h-i-j");
        assert_eq!(file_name("  ..hidden  "), "hidden");
        assert_eq!(file_name("   "), "untitled");
        assert_eq!(file_name(&"x".repeat(200)).len(), 80);
        let (a, b) = ([1u8; 16], [2u8; 16]);
        assert_ne!(stem("", &a), stem("", &b));
        assert_eq!(stem("", &a), "untitled--01010101");
    }

    #[test]
    fn the_download_wears_the_persona_s_name() {
        let root = "0123456789abcdef";
        assert_eq!(
            download_name(Some("Petey Petey Pete"), root),
            "hdt2-petey-petey-pete-01234567.zip"
        );
        assert_eq!(
            download_name(Some("  Ünïcorn!! (the 2nd) "), root),
            "hdt2-n-corn-the-2nd-01234567.zip"
        );
        assert_eq!(download_name(Some("馬"), root), "hdt2-01234567.zip");
        assert_eq!(download_name(None, root), "hdt2-01234567.zip");
        assert!(
            download_name(Some(&"a".repeat(100)), root).len() <= "hdt2--01234567.zip".len() + 40
        );
    }

    fn post(id: u8, genesis_ms: i64, dated_ms: Option<i64>) -> crate::record::documents::PublicDoc {
        crate::record::documents::PublicDoc {
            reply_to: None,
            thread_root: None,
            doc_id: [id; 16],
            title: format!("post {id}"),
            format: None,
            genesis_ms,
            head_ms: genesis_ms,
            thumb_hash: None,
            settled: false,
            trusted_only: false,
            onward: false,
            dated_ms,
            part_of: None,
        }
    }

    /// A page ending at a backdated post (the out-of-memory kill, 2026-10-09): every post exactly
    /// once, by the shelf's own order - and a fetch that ignores its cursor can't loop forever.
    #[tokio::test]
    async fn the_shelf_is_walked_by_the_date_it_shows() {
        // Five posts said "now"; two of them dated earlier, so they sort last - one of them at
        // the end of the first page of four. The shelf as the real query orders it
        // (`public_docs`): newest shown first, id ascending on a tie.
        let ordered = || {
            let mut shelf = vec![
                post(1, 1_000, None),
                post(2, 1_001, None),
                post(3, 1_002, Some(500)),
                post(4, 1_003, None),
                post(5, 1_004, Some(100)),
            ];
            shelf.sort_by_key(|p| (std::cmp::Reverse(p.display_ms()), p.doc_id));
            shelf
        };
        // ...and its cursor `(shown, id)`, taking what sorts after it. Counted: the walk by the right
        // key asks twice; by the first-said date it asked for the shelf again and again.
        let asked = std::cell::Cell::new(0);
        let fetch = |after: Option<(i64, [u8; 16])>| {
            asked.set(asked.get() + 1);
            async move {
                Ok(ordered()
                    .into_iter()
                    .filter(|p| match after {
                        None => true,
                        Some((ms, id)) => {
                            p.display_ms() < ms || (p.display_ms() == ms && p.doc_id > id)
                        }
                    })
                    .take(4)
                    .collect::<Vec<_>>())
            }
        };
        let all = every_page(4, fetch).await.unwrap();
        let ids: Vec<u8> = all.iter().map(|p| p.doc_id[0]).collect();
        assert_eq!(ids, [4, 2, 1, 3, 5], "each once, in the shelf's order");
        assert_eq!(asked.get(), 2, "a page, then the rest - never the shelf again");

        // A fetch that answers the same page whatever it is asked: the walk still ends.
        let stuck = |_after: Option<(i64, [u8; 16])>| async move {
            Ok(ordered().into_iter().take(3).collect::<Vec<_>>())
        };
        assert_eq!(every_page(3, stuck).await.unwrap().len(), 3);
    }

    /// What waits for the zip is held to its budget in bytes (2026-10-09, the out-of-memory kill):
    /// a file that doesn't fit waits until one ahead of it is written, and goes the moment it is.
    #[tokio::test]
    async fn the_queue_holds_bytes_to_its_budget() {
        let (send, mut entries) = tokio::sync::mpsc::channel::<Entry>(64);
        let mut out = Out {
            send: &send,
            manifest: Vec::new(),
            budget: Arc::new(tokio::sync::Semaphore::new(8)),
        };
        out.put("a".into(), vec![0; 6 * 1024]).await.unwrap();
        let second = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            out.put("b".into(), vec![0; 6 * 1024]),
        )
        .await;
        assert!(second.is_err(), "6 KiB more doesn't fit an 8 KiB budget with 6 waiting");
        let (name, _, share) = entries.recv().await.unwrap();
        assert_eq!(name, "a");
        drop(share); // written: its room is given back
        out.put("b".into(), vec![0; 6 * 1024]).await.unwrap();
        assert_eq!(entries.recv().await.unwrap().0, "b");
    }

    #[test]
    fn a_newline_never_breaks_the_meta_line() {
        let mut m = meta(Format::Marquee);
        m.title = "two\nlines".to_string();
        let line = meta_directive(&m);
        let parsed = marquee_parser::parse(&line).unwrap();
        let marquee_parser::Node::Document { children, .. } = parsed else { panic!() };
        assert!(matches!(children.first(), Some(marquee_parser::Node::Directive { .. })), "{line}");
    }
}
