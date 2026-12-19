//! The room lane (CHAT.md, slice 2): a room's messages, one chain per `(key, CHAT, room)`,
//! folded into a node memo and read back as the room's recent history.
//!
//! What lives here is everything the room lane needs beyond the post the room is:
//!
//! * **Saying.** A message is an entry on the speaker's own chain, on the room's instance -
//!   sealed under the room post's key when the room is sealed, so the words travel as
//!   ciphertext wherever the chain goes (ruling 3).
//! * **The memo.** `room_messages` in node.db, folded from every CHAT chain this node holds
//!   whenever a persona's chain moves - the sealed pair's "interleave at read" at any N.
//! * **The lane's gates.** Whether an exchange naming a room is one this node is in
//!   (`rooms_here`), and whether a dialer may hold a sealed room's chains
//!   (`instances_dialer_may_hold`) - the sync serve side asks both (ruling 4).
//! * **Reaching the room.** A participant's node pushes its chain to the creator's node,
//!   the directory of record; a reader asks that node who has spoken and pulls each
//!   participant's chain from it, one room-scoped exchange per participant (ruling 4).
//! * **The budget.** A node keeps the last ten thousand messages of a room, pruning each
//!   speaker's chain beneath that cut (ruling 6); the chains sync as suffixes.
//!
//! Sync is the durable lane; the fold heals whatever the live lane dropped. **Live** (slice 3,
//! ruling 5) is iroh-gossip: one topic per room, its id derived from the room's key for a
//! sealed room and from the post for an open one, carrying the same signed entries the
//! chains carry - a message is appended to the speaker's chain first, then published on the
//! topic, and a receiving node verifies and folds it through the very gate sync uses.
//! Presence and typing are beacons on the same topic, ephemeral, never persisted.
use anyhow::{anyhow, Context, Result};
use ringtome_proto::registry::{entry_type, service, ChatMessage};
use ringtome_proto::Payload;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::db::Db;
use crate::error::AppError;
use crate::record::store::Store;
use crate::AppState;

/// The room budget (CHAT.md, ruling 6): the newest messages a node keeps of one room, over
/// every speaker's chain. No knob.
pub const ROOM_BUDGET: u64 = 10_000;

/// One room's page of history, as the door serves it.
pub const HISTORY_PAGE: i64 = 50;

/// The rooms a persona has opened lately are the ones its node keeps synced (`sync_pass`).
const OPEN_ROOM_TTL_MS: i64 = 60 * 60 * 1000;

fn room_budget() -> u64 {
    if std::env::var("RINGTOME_LOCAL_TEST").is_ok() {
        if let Some(n) =
            std::env::var("RINGTOME_TEST_ROOM_BUDGET").ok().and_then(|v| v.parse::<u64>().ok())
        {
            return n.max(1);
        }
    }
    ROOM_BUDGET
}

/// The topic id's domain (CHAT.md, ruling 5): a sealed room's topic derives from its KEY,
/// so only key-holders can compute it; an open room's from the post's own name.
const TOPIC_DOMAIN: &[u8] = b"ringtome-chat/";

/// Frame kinds on a room's topic.
const FRAME_ENTRY: u8 = 0;
const FRAME_PRESENCE: u8 = 1;
/// A group room's "I said something" (plans/GROUP_ROOMS.md): the speaker's root and nothing
/// else. A group room's words are plaintext and go only where the room's door lets them, so its
/// topic never carries them: whoever hears a bell pulls the speaker's chain through the door.
const FRAME_BELL: u8 = 2;

/// How recently a socket on this node must have beaconed to be announced to a new neighbor: a
/// live socket beacons every ten seconds, so anyone quieter than this has left.
const LOCAL_BEACON_FRESH_MS: i64 = 12_000;

/// How long a presence beacon counts as "here", and a typing beacon as typing.
const PRESENCE_TTL_MS: i64 = 30_000;
const TYPING_TTL_MS: i64 = 6_000;

// The live lane's limits (security pass, 2026-10-21). A topic's frames are anybody's who can
// join it: a message from a speaker this node didn't hold started a whole room sync, one per
// frame, and a beacon was a bare 32-byte root - anyone shown here or typing, and a map that
// only grew.

/// The fewest milliseconds between two heals of one room (`heal`): however many frames ask,
/// a room is synced at most this often, one at a time.
const HEAL_FLOOR: std::time::Duration = std::time::Duration::from_secs(5);
/// Who a room's presence may hold at once, and the speakers it remembers having checked.
const PRESENCE_KEPT: usize = 512;

/// What a room's live lane tells the sockets watching it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveEvent {
    /// A message landed in the memo - re-read the floor.
    Message,
    /// Who is here, or typing, changed.
    Presence,
}

struct Presence {
    seen_ms: i64,
    typing_ms: i64,
}

/// One room this node is live in.
pub struct RoomLive {
    room_author: String,
    /// The group whose room this is: its topic rings bells instead of carrying entries.
    group: Option<ringtome_proto::roster::GroupId>,
    /// The hosted persona whose entering joined the topic - whose door the receive path
    /// pulls missing speakers through; handed to another persona here when that one leaves
    /// (`leave_live`).
    viewer_root: Mutex<String>,
    sender: tokio::sync::Mutex<iroh_gossip::GossipSender>,
    events: tokio::sync::broadcast::Sender<LiveEvent>,
    presence: Mutex<HashMap<String, Presence>>,
    /// The personas on THIS node beaconing into the room, and when each last did - who to
    /// announce again when a neighbor arrives (see `run_topic`).
    local: Mutex<HashMap<String, i64>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Speakers checked and found known here (`known_speaker`), so a beacon costs no read.
    known: Mutex<HashSet<String>>,
    /// A heal is running (`heal`), and another was asked for while it did.
    healing: AtomicBool,
    heal_wanted: AtomicBool,
}

impl RoomLive {
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<LiveEvent> {
        self.events.subscribe()
    }

    /// Who is here and who is typing, right now.
    pub fn presence_now(&self) -> (Vec<String>, Vec<String>) {
        let now = crate::clock::now_ms();
        let map = self.presence.lock().expect("presence poisoned");
        let mut here: Vec<String> = map
            .iter()
            .filter(|(_, p)| now - p.seen_ms < PRESENCE_TTL_MS)
            .map(|(r, _)| r.clone())
            .collect();
        let mut typing: Vec<String> = map
            .iter()
            .filter(|(_, p)| now - p.typing_ms < TYPING_TTL_MS)
            .map(|(r, _)| r.clone())
            .collect();
        here.sort();
        typing.sort();
        (here, typing)
    }

    /// Note a beacon: `Some(true)` typing, `Some(false)` stopped, `None` a plain "still
    /// here" that leaves the typing state alone (a heartbeat mid-sentence must not clear it).
    fn note_presence(&self, root: &str, typing: Option<bool>) {
        let mut map = self.presence.lock().expect("presence poisoned");
        note_beacon(&mut map, root, typing, crate::clock::now_ms());
    }
}

/// One beacon into a room's presence map, which holds only who is still here: a beacon older
/// than the TTL says nobody is, so it goes, and past `PRESENCE_KEPT` a newcomer waits for room.
fn note_beacon(map: &mut HashMap<String, Presence>, root: &str, typing: Option<bool>, now: i64) {
    map.retain(|_, p| now - p.seen_ms < PRESENCE_TTL_MS);
    if map.len() >= PRESENCE_KEPT && !map.contains_key(root) {
        return;
    }
    let p = map.entry(root.to_string()).or_insert(Presence { seen_ms: now, typing_ms: 0 });
    p.seen_ms = now;
    match typing {
        Some(true) => p.typing_ms = now,
        Some(false) => p.typing_ms = 0,
        None => {}
    }
}

/// The topics this node is in, by room.
#[derive(Clone, Default)]
pub struct Live(Arc<Mutex<HashMap<[u8; 16], Arc<RoomLive>>>>);

impl Live {
    pub fn get(&self, doc: &[u8; 16]) -> Option<Arc<RoomLive>> {
        self.0.lock().expect("live rooms poisoned").get(doc).cloned()
    }
}

/// The room's topic id (ruling 5), for a viewer: `None` for a sealed room whose key this
/// node cannot get - no key, no topic, which is the whole point of deriving it so.
async fn topic_id(
    state: &AppState,
    author_hex: &str,
    doc: &[u8; 16],
    viewer_hex: &str,
    sealed: bool,
) -> Option<iroh_gossip::TopicId> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(TOPIC_DOMAIN);
    // A group room's from its group, its doc and its first version's hash, which only a node
    // served the group's lanes ever learns (plans/GROUP_ROOMS.md).
    if let Some(room) = crate::roster::room_of(state, author_hex, &hex::encode(doc)).await {
        hasher.update(b"group/");
        hasher.update(&room.group);
        hasher.update(doc);
        hasher.update(&room.first_hash);
        return Some(iroh_gossip::TopicId::from_bytes(*hasher.finalize().as_bytes()));
    }
    if sealed {
        let key = room_key(state, author_hex, doc, viewer_hex).await?;
        hasher.update(&key);
    } else {
        hasher.update(author_hex.as_bytes());
        hasher.update(doc);
    }
    Some(iroh_gossip::TopicId::from_bytes(*hasher.finalize().as_bytes()))
}

/// Join a room's topic for a hosted persona, or hand back the join already standing. The
/// bootstrap is the creator's endpoints and every known speaker's - peers this node has
/// dialled on the room's lane, whose paths its endpoint remembers.
pub async fn join(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
) -> Result<Arc<RoomLive>> {
    if let Some(live) = state.live.get(doc) {
        return Ok(live);
    }
    let Some((head, _)) = room_head(state, author_hex, doc).await else {
        return Err(anyhow!("no such room is held here"));
    };
    let topic = topic_id(state, author_hex, doc, viewer_hex, head.trusted_only)
        .await
        .ok_or_else(|| anyhow!("the room's key hasn't arrived - no topic without it"))?;
    let doc_hex = hex::encode(doc);
    let group = room_group(state, author_hex, doc).await;
    let mut bootstrap: Vec<String> = creator_endpoints(state, author_hex).await;
    for speaker in recent_speakers(&state.node_db, author_hex, &doc_hex).await {
        for ep in speaker_endpoints(state, &speaker).await {
            if !bootstrap.contains(&ep) {
                bootstrap.push(ep);
            }
        }
    }
    // ...and a group room's every member's node, which holds the group (ruling 2 of GROUPS.md).
    if let Some(group) = &group {
        for ep in crate::roster::group_endpoints(state, group).await {
            if !bootstrap.contains(&ep) {
                bootstrap.push(ep);
            }
        }
    }
    let ours = state.endpoint.id().to_string();
    let bootstrap: Vec<iroh::EndpointId> =
        bootstrap.iter().filter(|e| **e != ours).filter_map(|e| e.parse().ok()).collect();
    let sub = state
        .gossip
        .subscribe(topic, bootstrap)
        .await
        .map_err(|e| anyhow!("joining the room's topic: {e}"))?;
    let (sender, receiver) = sub.split();
    let (events, _) = tokio::sync::broadcast::channel(64);
    let live = Arc::new(RoomLive {
        room_author: author_hex.to_string(),
        group,
        viewer_root: Mutex::new(viewer_hex.to_string()),
        sender: tokio::sync::Mutex::new(sender),
        events,
        presence: Mutex::new(HashMap::new()),
        local: Mutex::new(HashMap::new()),
        task: Mutex::new(None),
        known: Mutex::new(HashSet::new()),
        healing: AtomicBool::new(false),
        heal_wanted: AtomicBool::new(false),
    });
    let task = tokio::spawn(run_topic(state.clone(), *doc, receiver, live.clone()));
    *live.task.lock().expect("task poisoned") = Some(task);
    let mut map = state.live.0.lock().expect("live rooms poisoned");
    let live = map.entry(*doc).or_insert(live).clone();
    tracing::info!(room = %doc_hex, "joined the room's live lane");
    Ok(live)
}

/// One persona leaves a room's live lane. The lane is the node's, not the persona's: while
/// another persona here still has the room open it stays up (and if the leaver was the one
/// whose door the lane pulls speakers through, that job passes on); the last one out ends the
/// task and forgets the presence. Call after `close_room`, which is what this reads.
///
/// Found 2026-12-17 (plans/POLISH_AUDIT.md, item 2): leaving used to end the lane outright,
/// so every other persona on a shared server sat on a socket that never rang again.
pub async fn leave_live(state: &AppState, root_hex: &str, author_hex: &str, doc: &[u8; 16]) {
    let doc_hex = hex::encode(doc);
    let still_open: Vec<(String,)> = state
        .node_db
        .fetch_all(
            "SELECT root_pubkey FROM rooms_open
             WHERE room_author = ?1 AND room_doc = ?2 AND root_pubkey != ?3
             ORDER BY root_pubkey",
            (author_hex, doc_hex.as_str(), root_hex),
        )
        .await
        .unwrap_or_else(|e| {
            // Unknown is treated as "someone else may still be here": a lane left up costs a
            // topic subscription, a lane torn down under somebody costs them the room.
            tracing::warn!(room = %doc_hex, "reading who else has a room open: {e:#}");
            vec![(String::new(),)]
        });
    let mut map = state.live.0.lock().expect("live rooms poisoned");
    if let Some((successor,)) = still_open.first() {
        if let Some(live) = map.get(doc) {
            live.local.lock().expect("local presence poisoned").remove(root_hex);
            let mut viewer = live.viewer_root.lock().expect("viewer poisoned");
            if *viewer == root_hex && !successor.is_empty() {
                *viewer = successor.clone();
            }
        }
        return;
    }
    if let Some(live) = map.remove(doc) {
        if let Some(task) = live.task.lock().expect("task poisoned").take() {
            task.abort();
        }
    }
}

/// The topic's receive loop: every frame verified and folded through the gate sync uses,
/// so the live lane can only ever hand the memo what a sync could have (ruling 5).
async fn run_topic(
    state: AppState,
    doc: [u8; 16],
    mut receiver: iroh_gossip::GossipReceiver,
    live: Arc<RoomLive>,
) {
    use n0_future::StreamExt;
    while let Some(event) = receiver.next().await {
        match event {
            Ok(iroh_gossip::Event::Received(msg)) => {
                on_frame(&state, &doc, &msg.content, &live).await
            }
            // A new neighbor heard nothing said before it arrived - including the "here" each
            // socket beacons as it opens, which goes out while the topic has nobody to carry
            // it. Say it again for everyone here who is still beaconing (a socket does every
            // ten seconds), or the other side learns of them only at the next heartbeat: ten
            // seconds of an empty room with somebody in it (2026-10-02).
            Ok(iroh_gossip::Event::NeighborUp(_)) => {
                let now = crate::clock::now_ms();
                let here: Vec<String> = live
                    .local
                    .lock()
                    .expect("local presence poisoned")
                    .iter()
                    .filter(|(_, at)| now - **at < LOCAL_BEACON_FRESH_MS)
                    .map(|(root, _)| root.clone())
                    .collect();
                let state = state.clone();
                tokio::spawn(async move {
                    for root in here {
                        beacon(&state, &doc, &root, None).await;
                    }
                });
            }
            Ok(iroh_gossip::Event::Lagged) => {
                // Dropped frames are the sync lane's to heal: pull the room now.
                heal(&state, &doc, &live);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(room = %hex::encode(doc), error = ?e, "the room's topic ended");
                break;
            }
        }
    }
}

async fn on_frame(state: &AppState, doc: &[u8; 16], frame: &[u8], live: &Arc<RoomLive>) {
    let Some((&kind, rest)) = frame.split_first() else { return };
    if rest.len() < 32 {
        return;
    }
    let (root, payload) = rest.split_at(32);
    let root_hex = hex::encode(root);
    match kind {
        FRAME_PRESENCE => {
            // Unsigned, so only a speaker this node knows is shown: a stranger's beacon could
            // name anyone. Somebody new shows once their first line arrives.
            if !known_speaker(state, doc, live, &root_hex).await {
                return;
            }
            let typing = match payload.first() {
                Some(1) => Some(true),
                Some(0) => Some(false),
                _ => None,
            };
            live.note_presence(&root_hex, typing);
            let _ = live.events.send(LiveEvent::Presence);
        }
        // A group room's bell: a member said something, so pull their chain through the door. A
        // bell from anyone else is nothing to this room.
        FRAME_BELL => {
            let Some(group) = live.group else { return };
            if !crate::roster::is_member(state, &group, &root_hex).await {
                return;
            }
            live.note_presence(&root_hex, Some(false));
            let (state, doc, live) = (state.clone(), *doc, live.clone());
            tokio::spawn(async move {
                if pull_speaker(&state, &live.room_author, &doc, &root_hex, Some(&group)).await {
                    let _ = live.events.send(LiveEvent::Message);
                }
            });
        }
        // A group room's words never ride its topic: an entry on one is nobody honest's.
        FRAME_ENTRY if live.group.is_some() => {}
        FRAME_ENTRY => {
            let Ok(signed) = ringtome_proto::SignedEntry::decode(payload) else { return };
            let entry = signed.entry();
            if entry.chain.service != service::CHAT
                || entry.chain.instance != Some(*doc)
                || entry.entry_type != entry_type::CHAT_MESSAGE
            {
                return;
            }
            let Payload::Inline(bytes) = &entry.payload else { return };
            let Ok(msg) = ChatMessage::decode(bytes) else { return };
            if hex::encode(msg.room_author) != live.room_author {
                return;
            }
            live.note_presence(&root_hex, Some(false));
            ingest_live(state, &root_hex, payload.to_vec(), doc, live).await;
        }
        _ => {}
    }
}

/// A message off the topic, through the gate: the speaker's own database, their key tree,
/// the chain's link - the ingest sync runs. A speaker this node holds nothing of, or a gap
/// beneath the message, is the sync lane's to fill: pull the room and let the fold catch up.
async fn ingest_live(
    state: &AppState,
    root_hex: &str,
    bytes: Vec<u8>,
    doc: &[u8; 16],
    live: &Arc<RoomLive>,
) {
    let Some(root) = crate::pubkey::decode(root_hex) else { return };
    let held = state.user_dbs.get(root_hex).await.ok().flatten();
    let mut landed = false;
    if let Some(db) = held {
        let outcome = crate::net::sync::ingest_batch(
            &db,
            root,
            vec![bytes],
            false,
            Some(state.config.identity_chain_ceiling),
            Some(crate::net::sync::ROOM_SCOPE),
        )
        .await;
        landed = matches!(outcome, Ok(o) if o.received > 0);
    }
    if landed {
        crate::fold::fold_now(state, root_hex).await;
        let _ = live.events.send(LiveEvent::Message);
        return;
    }
    // Unknown speaker, or a link this node lacks: the durable lane heals it.
    heal(state, doc, live);
}

/// Pull the room through the durable lane, at most one sync at a time and one per
/// `HEAL_FLOOR`: asks that arrive while one runs are answered by the next. A frame from a
/// speaker this node didn't hold used to start a whole room sync each, unsigned frames
/// included, since the signature can't be checked without the speaker's chain.
fn heal(state: &AppState, doc: &[u8; 16], live: &Arc<RoomLive>) {
    live.heal_wanted.store(true, Ordering::SeqCst);
    if live.healing.swap(true, Ordering::SeqCst) {
        return;
    }
    let (state, doc, live) = (state.clone(), *doc, live.clone());
    tokio::spawn(async move {
        loop {
            while live.heal_wanted.swap(false, Ordering::SeqCst) {
                let viewer = live.viewer_root.lock().expect("viewer poisoned").clone();
                if sync_room(&state, &viewer, &live.room_author, &doc).await.is_ok() {
                    let _ = live.events.send(LiveEvent::Message);
                }
                tokio::time::sleep(HEAL_FLOOR).await;
            }
            live.healing.store(false, Ordering::SeqCst);
            // An ask that landed between the last look and standing down is still answered.
            if !live.heal_wanted.load(Ordering::SeqCst) || live.healing.swap(true, Ordering::SeqCst)
            {
                return;
            }
        }
    });
}

/// Does this node know `root` as a speaker - a line of theirs in this room, or anything of
/// theirs held? Remembered once true (to `PRESENCE_KEPT`), so a beacon costs no read.
async fn known_speaker(state: &AppState, doc: &[u8; 16], live: &RoomLive, root: &str) -> bool {
    if live.known.lock().expect("known speakers poisoned").contains(root) {
        return true;
    }
    let spoke: Option<(i64,)> = state
        .node_db
        .fetch_optional(
            "SELECT 1 FROM room_messages WHERE speaker_root = ?1 AND room_doc = ?2 LIMIT 1",
            (root, hex::encode(doc)),
        )
        .await
        .unwrap_or(None);
    let known = spoke.is_some() || state.user_dbs.db_mtime_ms(root).is_some();
    if known {
        let mut set = live.known.lock().expect("known speakers poisoned");
        if set.len() < PRESENCE_KEPT {
            set.insert(root.to_string());
        }
    }
    known
}

fn entry_frame(root_hex: &str, bytes: &[u8]) -> Option<bytes::Bytes> {
    let root = crate::pubkey::decode(root_hex)?;
    let mut frame = Vec::with_capacity(1 + 32 + bytes.len());
    frame.push(FRAME_ENTRY);
    frame.extend_from_slice(&root);
    frame.extend_from_slice(bytes);
    Some(bytes::Bytes::from(frame))
}

fn bell_frame(root_hex: &str) -> Option<bytes::Bytes> {
    let root = crate::pubkey::decode(root_hex)?;
    let mut frame = Vec::with_capacity(33);
    frame.push(FRAME_BELL);
    frame.extend_from_slice(&root);
    Some(bytes::Bytes::from(frame))
}

/// Pull one speaker's chain for a room, now: from their own nodes, the creator's, then (for a
/// group room) every member's. Whether anything landed.
async fn pull_speaker(
    state: &AppState,
    author_hex: &str,
    doc: &[u8; 16],
    speaker: &str,
    group: Option<&ringtome_proto::roster::GroupId>,
) -> bool {
    if crate::identity::is_hosted(&state.node_db, speaker).await.unwrap_or(false) {
        return false; // already here, whole
    }
    let mut candidates = speaker_endpoints(state, speaker).await;
    let mut more = creator_endpoints(state, author_hex).await;
    if let Some(group) = group {
        more.extend(crate::roster::group_endpoints(state, group).await);
    }
    for ep in more {
        if !candidates.contains(&ep) {
            candidates.push(ep);
        }
    }
    match crate::net::sync::sync_room_with_first(state, speaker, &candidates, *doc).await {
        Ok((_, stats)) => {
            crate::fold::fold_now(state, speaker).await;
            stats.received > 0
        }
        Err(_) => false,
    }
}

/// Publish a just-appended message on the room's topic (ruling 5: append first, publish
/// after), and tell this node's own sockets.
pub async fn broadcast_entry(state: &AppState, doc: &[u8; 16], root_hex: &str, bytes: &[u8]) {
    let Some(live) = state.live.get(doc) else { return };
    live.note_presence(root_hex, Some(false));
    let _ = live.events.send(LiveEvent::Message);
    let frame =
        if live.group.is_some() { bell_frame(root_hex) } else { entry_frame(root_hex, bytes) };
    let Some(frame) = frame else { return };
    let sender = live.sender.lock().await;
    if let Err(e) = sender.broadcast(frame).await {
        tracing::debug!(room = %hex::encode(doc), error = ?e, "publishing a message on the topic failed");
    }
}

/// A presence beacon: "I am here", and typing started, stopped, or unchanged (`None` - the
/// heartbeat), for the room's live peers and this node's own sockets.
pub async fn beacon(state: &AppState, doc: &[u8; 16], root_hex: &str, typing: Option<bool>) {
    let Some(live) = state.live.get(doc) else { return };
    live.note_presence(root_hex, typing);
    live.local
        .lock()
        .expect("local presence poisoned")
        .insert(root_hex.to_string(), crate::clock::now_ms());
    let _ = live.events.send(LiveEvent::Presence);
    let Some(root) = crate::pubkey::decode(root_hex) else { return };
    let mut frame = Vec::with_capacity(34);
    frame.push(FRAME_PRESENCE);
    frame.extend_from_slice(&root);
    frame.push(match typing {
        Some(true) => 1,
        Some(false) => 0,
        None => 2,
    });
    let sender = live.sender.lock().await;
    if let Err(e) = sender.broadcast(bytes::Bytes::from(frame)).await {
        tracing::debug!(room = %hex::encode(doc), error = ?e, "presence beacon failed");
    }
}

/// One message as the history door serves it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Message {
    pub speaker: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_avatar: Option<String>,
    pub leaf: String,
    pub seq: u64,
    pub said_ms: i64,
    /// The words - `None` for a sealed message this reader has no key for.
    pub words: Option<String>,
    pub hash: String,
    /// The emoji said in answer to this line (CHAT.md, slice 9), most first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<Reaction>,
    /// The words are a later edit's (slice 8).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub edited: bool,
    /// A moderation act, said in the room (ruling 8): `"muted"` or `"unmuted"`, and whom.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice_subject: Option<String>,
    /// What the line was made with, when not a person at a browser (made_with.rs): `"ai-agent"` or
    /// `"api-key"`, the line's own or any edit's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub made_with: Option<String>,
}

/// One stack of emoji under a line: the shortcode, how many said it, and who.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Reaction {
    pub emoji: String,
    pub count: usize,
    pub who: Vec<Reactor>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Reactor {
    pub root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// This persona's standing reactions with `emoji` on `target`, by entry hash - every one a
/// take-back must name, since the stack counts a person once however often they said it.
/// Sealed bodies open with the room's key.
async fn my_reactions(
    state: &AppState,
    root_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
    target: &[u8; 32],
    emoji: &str,
) -> Result<Vec<[u8; 32]>, AppError> {
    let rows: Vec<(Vec<u8>, Vec<u8>, i64)> = state
        .node_db
        .fetch_all(
            "SELECT entry_hash, body, sealed FROM room_reactions
             WHERE room_author = ?1 AND room_doc = ?2 AND target_hash = ?3 AND speaker_root = ?4 AND withdrawn = 0
             ORDER BY said_ms DESC, seq DESC",
            (author_hex, hex::encode(doc), target.to_vec(), root_hex),
        )
        .await
        .context("reading a persona's own reactions")
        .map_err(AppError::Internal)?;
    let needs_key = rows.iter().any(|r| r.2 != 0);
    let key = if needs_key { room_key(state, author_hex, doc, root_hex).await } else { None };
    let mut mine = Vec::new();
    for (hash, body, sealed) in rows {
        let said = if sealed != 0 {
            key.and_then(|k| crate::record::private::open_post_body(&body, &k))
                .and_then(|b| String::from_utf8(b).ok())
        } else {
            String::from_utf8(body).ok()
        };
        if said.as_deref() == Some(emoji) {
            if let Ok(h) = <[u8; 32]>::try_from(hash.as_slice()) {
                mine.push(h);
            }
        }
    }
    Ok(mine)
}

/// A reaction's body: one emoji shortcode, as the picker writes it.
fn is_shortcode(words: &str) -> bool {
    let inner = words.strip_prefix(':').and_then(|w| w.strip_suffix(':'));
    matches!(inner, Some(i) if !i.is_empty() && i.len() <= 48 && i.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'+' || b == b'-'))
}

/// A sticker said in answer to a line (Curtis, 2026-09-28): exactly one picture embed and nothing
/// else - `![<alt>](<target>)` - naming either one of the speaker's own private pictures (the say
/// bakes it into the room, as a line's picture) or a public picture already on the network, as a
/// sticker somebody else said is when you add yours to it. The target, or `None`.
fn sticker_target(words: &str) -> Option<&str> {
    let inner = words.strip_prefix("![")?.strip_suffix(')')?;
    let (alt, target) = inner.split_once("](")?;
    if alt.len() > 64
        || alt.contains(['[', ']', '\n'])
        || target.is_empty()
        || target.contains(['(', ')', ' ', '\n'])
    {
        return None;
    }
    let own_private = target.starts_with("/api/identity/") && target.contains("/body");
    (own_private || crate::record::bake::twin_address(target).is_some()).then_some(target)
}

/// What a reaction may say: one emoji shortcode, or one sticker. `baked` for the words as the
/// memo holds them, after the say - then a sticker must name a public picture, never a private one.
fn is_reaction(words: &str, baked: bool) -> bool {
    is_shortcode(words)
        || sticker_target(words)
            .is_some_and(|t| !baked || crate::record::bake::twin_address(t).is_some())
}

/// The emoji stacked under each of `targets` (CHAT.md, slice 9): the memo's rows plus any
/// the archive handed over, one per person per emoji however often they said it, opened
/// with the room's key when sealed, most-said first. Names off the bylines memo.
async fn stack_reactions(
    state: &AppState,
    author_hex: &str,
    doc_hex: &str,
    targets: &[Vec<u8>],
    extra: Vec<(Vec<u8>, String, Vec<u8>, i64)>,
    key: Option<[u8; 32]>,
) -> HashMap<String, Vec<Reaction>> {
    let mut raw: Vec<(Vec<u8>, String, Vec<u8>, i64)> = extra;
    for chunk in targets.chunks(200) {
        let marks: Vec<String> = (0..chunk.len()).map(|i| format!("?{}", i + 3)).collect();
        let sql = format!(
            "SELECT target_hash, speaker_root, body, sealed FROM room_reactions
             WHERE room_author = ?1 AND room_doc = ?2 AND withdrawn = 0 AND target_hash IN ({})",
            marks.join(",")
        );
        let mut params: Vec<turso::Value> = vec![
            turso::Value::Text(author_hex.to_string()),
            turso::Value::Text(doc_hex.to_string()),
        ];
        params.extend(chunk.iter().map(|h| turso::Value::Blob(h.clone())));
        if let Ok(rows) =
            state.node_db.fetch_all::<(Vec<u8>, String, Vec<u8>, i64)>(&sql, params).await
        {
            raw.extend(rows);
        }
    }
    // (target, emoji) -> the people, each once.
    let mut stacks: HashMap<String, Vec<(String, Vec<String>)>> = HashMap::new();
    for (target, speaker, body, sealed) in raw {
        let emoji = if sealed != 0 {
            key.and_then(|k| crate::record::private::open_post_body(&body, &k))
                .and_then(|b| String::from_utf8(b).ok())
        } else {
            String::from_utf8(body).ok()
        };
        let Some(emoji) = emoji.filter(|e| is_reaction(e, true)) else { continue };
        let per_target = stacks.entry(hex::encode(target)).or_default();
        match per_target.iter_mut().find(|(e, _)| *e == emoji) {
            Some((_, who)) => {
                if !who.contains(&speaker) {
                    who.push(speaker);
                }
            }
            None => per_target.push((emoji, vec![speaker])),
        }
    }
    let everyone: Vec<String> =
        stacks.values().flat_map(|v| v.iter().flat_map(|(_, who)| who.iter().cloned())).collect();
    let bylines = crate::profiles::bylines(&state.node_db, &everyone).await.unwrap_or_default();
    stacks
        .into_iter()
        .map(|(target, mut per)| {
            per.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
            let stacked = per
                .into_iter()
                .map(|(emoji, who)| Reaction {
                    count: who.len(),
                    who: who
                        .into_iter()
                        .map(|root| Reactor {
                            name: bylines.get(&root).and_then(|b| b.name.clone()),
                            root,
                        })
                        .collect(),
                    emoji,
                })
                .collect();
            (target, stacked)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The room post, as this node holds it

/// The room's header and the stamp of its current version: the user db when the author is
/// held here, the fragment store otherwise. `None` when the post is not held at all.
/// user-db open 1 of 2 (tests/conventions.rs): the room post's own header.
pub async fn room_head(
    state: &AppState,
    author_hex: &str,
    doc: &[u8; 16],
) -> Option<(ringtome_proto::registry::DocHeaderPlain, i64)> {
    // A group room's post is on its author's lane for the group (plans/GROUP_ROOMS.md); closed,
    // it closed when this node first saw it so.
    if let Some(room) = crate::roster::room_of(state, author_hex, &hex::encode(doc)).await {
        let stamp = match room.closed_ms {
            Some(at) if room.header.settled => at,
            _ => room.header.genesis_ms.unwrap_or(0),
        };
        return Some((room.header, stamp));
    }
    if let Ok(Some(db)) = state.user_dbs.get(author_hex).await {
        if let Ok(Some(entry)) = crate::record::documents::public_header_entry(&db, doc).await {
            if let Payload::Inline(payload) = &entry.entry().payload {
                if let Ok(h) = ringtome_proto::registry::DocHeaderPlain::decode(payload) {
                    return Some((h, entry.entry().timestamp_ms));
                }
            }
        }
    }
    let entry = crate::fragments::held_entry(&state.node_db, author_hex, &hex::encode(doc))
        .await
        .ok()
        .flatten()?;
    let Payload::Inline(payload) = &entry.entry().payload else { return None };
    let h = ringtome_proto::registry::DocHeaderPlain::decode(payload).ok()?;
    Some((h, entry.entry().timestamp_ms))
}

/// The group a room belongs to, when it is a group's (plans/GROUP_ROOMS.md).
pub async fn room_group(
    state: &AppState,
    author_hex: &str,
    doc: &[u8; 16],
) -> Option<ringtome_proto::roster::GroupId> {
    crate::roster::room_of(state, author_hex, &hex::encode(doc)).await.map(|r| r.group)
}

/// Is this post a room this node holds?
async fn is_room(state: &AppState, author_hex: &str, doc: &[u8; 16]) -> bool {
    room_head(state, author_hex, doc)
        .await
        .is_some_and(|(h, _)| h.format == Some(ringtome_proto::registry::doc_format::ROOM))
}

/// Is this room a two-person chat (CHAT.md, ruling 12)? The signed header says so, so
/// every door reads it the same way wherever the room is held, and nobody has to open a
/// seal to learn what kind of room they are holding.
pub async fn is_im(state: &AppState, author_hex: &str, doc: &[u8; 16]) -> bool {
    room_head(state, author_hex, doc).await.is_some_and(|(h, _)| h.im)
}

/// The other person in an IM, as this persona sees it (ruling 12): the author, when the
/// room is someone else's; the one member the seal admits, when it is this persona's own.
/// None when the room is not an IM, or when this node cannot say who the pair is.
pub async fn im_other(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
) -> Option<String> {
    if !is_im(state, author_hex, doc).await {
        return None;
    }
    if author_hex != viewer_hex {
        return Some(author_hex.to_string());
    }
    crate::postkeys::members(&state.node_db, author_hex, &hex::encode(doc))
        .await
        .ok()?
        .into_iter()
        .find(|m| m != viewer_hex)
}

/// The room a chain instance names, as this node knows it: the author of a hosted
/// persona's room post (the node shelf memo), else a room a hosted persona opened.
pub(crate) async fn room_author_of(node_db: &Db, instance: &[u8; 16]) -> Result<Option<String>> {
    let doc_hex = hex::encode(instance);
    if let Some(author) = crate::nodeshelf::room_author(node_db, &doc_hex).await? {
        return Ok(Some(author));
    }
    // A group's room (plans/GROUP_ROOMS.md): every member's node is in it.
    if let Some(author) = crate::roster::room_author_by_doc(node_db, &doc_hex).await {
        return Ok(Some(author));
    }
    let row: Option<(String,)> = node_db
        .fetch_optional(
            "SELECT room_author FROM rooms_open WHERE room_doc = ?1 LIMIT 1",
            (doc_hex.as_str(),),
        )
        .await
        .context("reading an open room's author")?;
    if let Some((author,)) = row {
        return Ok(Some(author));
    }
    // ...and a room somebody here has SPOKEN in, whether or not they have it open (Curtis,
    // 2026-09-20): the memo names the room every held message belongs to, and a node holding
    // a room's words is in that room by the only definition that matters at the lane. Without
    // this, the first word of a chat somebody said and then closed the window on would be
    // served to nobody - not even to the room's own creator, coming to ask for it.
    let row: Option<(String,)> = node_db
        .fetch_optional(HELD_ROOM_AUTHOR, (doc_hex,))
        .await
        .context("reading a held room's author")?;
    Ok(row.map(|(a,)| a))
}

/// A held room's author by its doc: a seek on `room_messages_by_doc` (node rung 74). Named so
/// the plan test pins it.
const HELD_ROOM_AUTHOR: &str = "SELECT room_author FROM room_messages WHERE room_doc = ?1 LIMIT 1";

/// Is ANY of these instances a room this node is in - a hosted persona's own, or one a
/// hosted persona opened? The sync serve side's lane gate (CHAT.md, ruling 4).
pub async fn rooms_here(state: &AppState, instances: &[[u8; 16]]) -> bool {
    for i in instances {
        if room_author_of(&state.node_db, i).await.ok().flatten().is_some() {
            return true;
        }
    }
    false
}

/// A proof of the key for each room named whose key this node holds (CHAT.md; Curtis,
/// 2026-09-20): what the dialer shows a sealed room's door instead of a persona.
pub async fn key_proofs_for(
    state: &AppState,
    instances: &[[u8; 16]],
    our_endpoint: &[u8; 32],
    peer_endpoint: &[u8; 32],
) -> Vec<([u8; 16], [u8; 32])> {
    let mut out = Vec::new();
    for i in instances {
        let Some(key) = held_room_key(state, i).await else { continue };
        out.push((*i, ringtome_proto::sync::room_key_proof(&key, i, our_endpoint, peer_endpoint)));
    }
    out
}

/// A sealed room's door on the fragment lane: the asker's persona must be admitted by the
/// seal and served by the dialing endpoint - or, for a room its author marked onward, the
/// dialer may show the room's key instead (Curtis, 2026-09-20).
async fn fragment_door_admits(
    state: &AppState,
    conn: &iroh::endpoint::Connection,
    head: &ringtome_proto::registry::DocHeaderPlain,
    author_hex: &str,
    doc: &[u8; 16],
    for_root: &[u8; 32],
    key_proof: Option<[u8; 32]>,
) -> bool {
    // A group room's door is the roster (plans/GROUP_ROOMS.md): the asker a member now, and the
    // dialing node one known to speak for them.
    if let Some(group) = room_group(state, author_hex, doc).await {
        let dialer = crate::net::sync::endpoint_to_id(&hex::encode(conn.remote_id().as_bytes()));
        return crate::roster::dialer_speaks_for_member(
            state,
            &group,
            &dialer,
            &hex::encode(for_root),
        )
        .await;
    }
    if !head.trusted_only {
        return true;
    }
    let doc_hex = hex::encode(doc);
    let peer: [u8; 32] = *conn.remote_id().as_bytes();
    if head.onward || head.im {
        if let (Some(proof), Some(key)) = (key_proof, held_room_key(state, doc).await) {
            let ours: [u8; 32] = *state.endpoint.id().as_bytes();
            if proof_shows_key(&key, doc, &[(*doc, proof)], &peer, &ours) {
                return true;
            }
        }
    }
    let for_hex = hex::encode(for_root);
    if !crate::idface::seal_admits(state, author_hex, &doc_hex, &for_hex, None).await {
        return false;
    }
    crate::net::sync::endpoint_serves_any(&state.node_db, &[for_hex], &conn.remote_id().to_string())
        .await
        .unwrap_or(false)
}

/// One room's key proof for a fragment-lane ask (Curtis, 2026-09-20): the same keyed hash
/// the Hello carries, bound to this connection's two endpoints.
pub async fn key_proof_for(
    state: &AppState,
    instance: &[u8; 16],
    peer_endpoint: &[u8; 32],
) -> Option<[u8; 32]> {
    let key = held_room_key(state, instance).await?;
    let ours: [u8; 32] = *state.endpoint.id().as_bytes();
    Some(ringtome_proto::sync::room_key_proof(&key, instance, &ours, peer_endpoint))
}

/// The key this node holds for a room, by instance: the room post's key, in the node's key
/// ring, whoever put it there - the author's own node at the mint, or the key lane.
async fn held_room_key(state: &AppState, instance: &[u8; 16]) -> Option<[u8; 32]> {
    let author = room_author_of(&state.node_db, instance).await.ok().flatten()?;
    crate::postkeys::lookup(&state.node_db, &author, &hex::encode(instance)).await.ok().flatten()
}

/// Does this dialer's Hello show the key to this room, bound to this connection?
fn proof_shows_key(
    key: &[u8; 32],
    instance: &[u8; 16],
    proofs: &[([u8; 16], [u8; 32])],
    prover: &[u8; 32],
    verifier: &[u8; 32],
) -> bool {
    let want = ringtome_proto::sync::room_key_proof(key, instance, prover, verifier);
    // Constant time over the proof: a mismatch must not say HOW it missed.
    proofs.iter().any(|(i, p)| {
        i == instance && p.iter().zip(want.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    })
}

/// The instances a dialer may hold chains of: every open room; a sealed room when the
/// dialing endpoint serves a persona the room's seal admits (CHAT.md, ruling 4 - the room's
/// door at the lane, judged as the key lane judges), or - for a room its author marked
/// ONWARD - when the dialer shows the key itself (Curtis, 2026-09-20: "the node should
/// return a trusted+onward chain to anyone who can prove that they hold the key that could
/// read that chain"). The words are ciphertext to everyone else, and the key travels the
/// trust web the author asked for, so the proof is the honest gate. A plain sealed room
/// keeps the strict one: there the author's own list is the whole story, and an untrust
/// must still stop what comes next.
pub async fn instances_dialer_may_hold(
    state: &AppState,
    instances: &[[u8; 16]],
    key_proofs: &[([u8; 16], [u8; 32])],
    dialer_hex: &str,
    our_endpoint: &[u8; 32],
    // The persona whose chains this exchange carries, when the dialer proved itself one of its
    // nodes - a member pushing their own room chain.
    proven: Option<&str>,
) -> Vec<[u8; 16]> {
    let mut out = Vec::with_capacity(instances.len());
    for i in instances {
        let Some(author) = room_author_of(&state.node_db, i).await.ok().flatten() else { continue };
        // A group room's chains go to a node speaking for a member now (plans/GROUP_ROOMS.md):
        // a removed member's node is refused what was said after, and its own new lines with it.
        if let Some(group) = room_group(state, &author, i).await {
            let dialer = crate::net::sync::endpoint_to_id(dialer_hex);
            if crate::roster::dialer_member(state, &group, &dialer, proven).await.is_some() {
                out.push(*i);
            }
            continue;
        }
        let Some((head, _)) = room_head(state, &author, i).await else { continue };
        if !head.trusted_only {
            out.push(*i);
            continue;
        }
        // Who the dialer serves, from the peer ledger; any one of them admitted opens the lane.
        // The key, shown: an onward room answers to it - and so does a chat for two (Curtis,
        // 2026-09-20). The reservation that keeps a plain sealed room strict is that its
        // audience can change, and an untrust must stop what comes next; an IM's audience is
        // a PAIR, which is the one size that cannot change (ruling 12), so the key is the
        // whole story there. It has to be: the pair need not follow each other, and without
        // it the lane asks the peer ledger for roots neither side has any reason to hold -
        // which is how a chat's first word could be said and never arrive.
        if (head.onward || head.im) && !key_proofs.is_empty() {
            if let Some(key) = held_room_key(state, i).await {
                let prover = crate::pubkey::decode(&crate::net::sync::endpoint_to_id(dialer_hex))
                    .unwrap_or([0u8; 32]);
                if proof_shows_key(&key, i, key_proofs, &prover, our_endpoint) {
                    out.push(*i);
                    continue;
                }
            }
        }
        let dialer = crate::net::sync::endpoint_to_id(dialer_hex);
        let served =
            crate::net::sync::roots_served_by(&state.node_db, &dialer).await.unwrap_or_default();
        let doc_hex = hex::encode(i);
        for root in served {
            if crate::idface::seal_admits(state, &author, &doc_hex, &root, None).await {
                out.push(*i);
                break;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Opening, saying, reading

/// Note that a hosted persona opened a room: the beat keeps it synced for a while.
pub async fn open_room(
    node_db: &Db,
    root_hex: &str,
    author_hex: &str,
    doc_hex: &str,
) -> Result<()> {
    node_db
        .execute(
            "INSERT INTO rooms_open (root_pubkey, room_author, room_doc, opened_ms, synced_ms)
             VALUES (?1, ?2, ?3, ?4, 0)
             ON CONFLICT (root_pubkey, room_author, room_doc) DO UPDATE SET opened_ms = excluded.opened_ms",
            (root_hex, author_hex, doc_hex, crate::clock::now_ms()),
        )
        .await
        .context("noting an open room")?;
    Ok(())
}

/// Forget an opened room (the leave door).
pub async fn close_room(
    node_db: &Db,
    root_hex: &str,
    author_hex: &str,
    doc_hex: &str,
) -> Result<()> {
    node_db
        .execute(
            "DELETE FROM rooms_open WHERE root_pubkey = ?1 AND room_author = ?2 AND room_doc = ?3",
            (root_hex, author_hex, doc_hex),
        )
        .await
        .context("forgetting an open room")?;
    Ok(())
}

/// Is the room closed (CHAT.md, ruling 10 - the settled wish on the room post)? The stamp
/// of the version that closed it, so history minted after it stays unserved.
pub async fn closed_at(state: &AppState, author_hex: &str, doc: &[u8; 16]) -> Option<i64> {
    let (head, stamp) = room_head(state, author_hex, doc).await?;
    head.settled.then_some(stamp)
}

/// Say one thing in a room: the message on this persona's own chain, on the room's
/// instance, sealed under the room's key when the room is (CHAT.md, ruling 3). The door
/// has already admitted the speaker; this refuses a closed room (ruling 10), a room whose
/// key this node cannot get, and silence.
#[allow(clippy::too_many_arguments)]
pub async fn say(
    state: &AppState,
    data: &Store,
    root_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
    words: &str,
    reacts_to: Option<[u8; 32]>,
    retract: bool,
    edits: Option<[u8; 32]>,
    deletes: Option<[u8; 32]>,
    notice: Option<(u64, [u8; 32])>,
    // What the line was made with, when not a person at a browser (made_with.rs): signed into it.
    made_with: Option<&str>,
) -> Result<(u64, i64), AppError> {
    let words = words.trim();
    if words.is_empty() && deletes.is_none() {
        return Err(AppError::BadRequest(crate::msg!("chat.say-something", "say something")));
    }
    // An edit or a delete (slice 8) names a line of this speaker's own, held here and not
    // already deleted: the chain keeps every entry, the memo remembers the line's fate.
    for target in [edits, deletes].into_iter().flatten() {
        let own: Option<(i64,)> = state
            .node_db
            .fetch_optional(
                "SELECT deleted FROM room_messages WHERE room_author = ?1 AND room_doc = ?2 AND entry_hash = ?3 AND speaker_root = ?4",
                (author_hex, hex::encode(doc), target.to_vec(), root_hex),
            )
            .await
            .context("looking for the line to change")
            .map_err(AppError::Internal)?;
        match own {
            None => {
                return Err(AppError::NotFound(crate::msg!(
                    "chat.thats-not-a-line-of-yours",
                    "that isn't a line of yours here"
                )))
            }
            Some((d,)) if d != 0 => {
                return Err(AppError::BadRequest(crate::msg!(
                    "chat.that-line-is-already-deleted",
                    "that line is already deleted"
                )))
            }
            _ => {}
        }
    }
    // A delete says nothing of its own: the entry's body is the one word it is.
    let words = if deletes.is_some() { "deleted" } else { words };
    // A reaction (slice 9): one emoji shortcode - or one sticker (2026-09-28) - answering a line this
    // node holds of the room. No mentions, no notice - just the stack under the line; a sticker of
    // the speaker's own is baked into the room like a line's picture. Taken back
    // (`retract`) by naming the reaction it withdraws: the chain keeps both, the memo stops
    // counting.
    let mut retracts: Option<[u8; 32]> = deletes;
    if let Some(target) = reacts_to {
        if !is_reaction(words, false) {
            return Err(AppError::BadRequest(crate::msg!(
                "chat.a-reaction-is-one-emoji",
                "a reaction is one emoji or one sticker"
            )));
        }
        if retract {
            let mut standing =
                my_reactions(state, root_hex, author_hex, doc, &target, words).await?;
            let Some(last) = standing.pop() else {
                return Err(AppError::NotFound(crate::msg!(
                    "chat.you-havent-said-that-emoji-here",
                    "you haven't said that emoji here"
                )));
            };
            // Every earlier copy but the last is taken back by its own quiet entry; the last
            // rides the ordinary road below, fold, topic and push included.
            for earlier in standing {
                let quiet = ChatMessage {
                    room_author: crate::pubkey::decode(author_hex).unwrap_or([0u8; 32]),
                    body: words.as_bytes().to_vec(),
                    sealed: false,
                    refs: Vec::new(),
                    mentions: Vec::new(),
                    reacts_to: Some(target),
                    retracts: Some(earlier),
                    edits: None,
                    notice: None,
                    made_with: None,
                }
                .encode()
                .map_err(|e| AppError::Internal(anyhow!("encoding a take-back: {e}")))?;
                crate::record::imaol::append_on(
                    data.db(),
                    data.signer(),
                    service::CHAT,
                    Some(*doc),
                    entry_type::CHAT_MESSAGE,
                    Payload::Inline(quiet),
                )
                .await?;
            }
            retracts = Some(last);
        }
        let held: Option<(i64,)> = state
            .node_db
            .fetch_optional(
                "SELECT 1 FROM room_messages WHERE room_author = ?1 AND room_doc = ?2 AND entry_hash = ?3",
                (author_hex, hex::encode(doc), target.to_vec()),
            )
            .await
            .context("looking for the line a reaction answers")
            .map_err(AppError::Internal)?;
        if held.is_none() {
            return Err(AppError::NotFound(crate::msg!(
                "chat.no-such-line-to-react-to",
                "that line isn't here to react to"
            )));
        }
    }
    if words.len() > ChatMessage::MAX_BODY_BYTES {
        return Err(AppError::BadRequest(crate::msg!(
            "chat.that-is-too-long-for-one-message",
            "that is too long for one message"
        )));
    }
    let Some((head, _)) = room_head(state, author_hex, doc).await else {
        return Err(AppError::NotFound(crate::msg!(
            "chat.no-such-room-is-held-here",
            "can't find that room"
        )));
    };
    if head.format != Some(ringtome_proto::registry::doc_format::ROOM) {
        return Err(AppError::BadRequest(crate::msg!(
            "chat.that-post-is-not-a-room",
            "that post is not a room"
        )));
    }
    if head.settled {
        return Err(AppError::BadRequest(crate::msg!(
            "chat.this-room-is-closed",
            "this room is closed"
        )));
    }
    // A group's room hears its members only (plans/GROUP_ROOMS.md; Curtis, 2026-10-16: a removed
    // member "shouldn't be able to keep posting in a room"). The routes' door asked already; this
    // is the say's own, for every road that reaches it.
    let group = room_group(state, author_hex, doc).await;
    if let Some(group) = &group {
        if !crate::roster::is_member(state, group, root_hex).await {
            return Err(AppError::Forbidden(crate::msg!(
                "chat.this-room-is-the-groups",
                "this room is the group's, and only its members talk here"
            )));
        }
    }
    // Muted (ruling 8): the room hid this persona, and an honest node does not grow a chain
    // whose words no floor will show. The creator's own notices are exempt, since the mute
    // is the creator's act and they are never muted in their own room.
    if notice.is_none()
        && muted_in(state, root_hex, author_hex, &hex::encode(doc)).await.contains(root_hex)
    {
        return Err(AppError::Forbidden(crate::msg!(
            "chat.youve-been-muted-by-the-room",
            "you've been muted by the room"
        )));
    }
    let author = crate::pubkey::decode(author_hex).ok_or_else(|| {
        AppError::BadRequest(crate::msg!("chat.bad-room-author", "bad room author"))
    })?;
    // The room's key first: a sealed room seals its words and its pictures under one key.
    let key = if head.trusted_only {
        let Some(key) = room_key(state, author_hex, doc, root_hex).await else {
            return Err(AppError::Forbidden(crate::msg!(
                "chat.the-rooms-key-hasnt-arrived",
                "this room isn't ready on this computer yet"
            )));
        };
        Some(key)
    } else {
        None
    };
    // Media rides the room the way it rides a share (ruling 11): the say bakes - a line's words, and
    // a fresh sticker (2026-09-28); never an emoji, a take-back (it names the words as they were
    // baked) or somebody else's public sticker, which is already on the network.
    let fresh_sticker = reacts_to.is_some()
        && !retract
        && sticker_target(words).is_some_and(|t| t.starts_with("/api/identity/"));
    let (words, refs) = if (reacts_to.is_some() && !fresh_sticker) || deletes.is_some() {
        (words.to_string(), Vec::new())
    } else {
        bake_words(state, data, root_hex, &author, doc, &head, key, group.as_ref(), words).await?
    };
    if words.len() > ChatMessage::MAX_BODY_BYTES {
        return Err(AppError::BadRequest(crate::msg!(
            "chat.that-is-too-long-for-one-message",
            "that is too long for one message"
        )));
    }
    // The people the words name (slice 6): never the speaker; in a sealed room only those
    // the seal admits - the notice is served under the room's door, and a bell that rings
    // for a room one may not enter would say the room exists.
    let mut mentions: Vec<[u8; 32]> = Vec::new();
    let named_in_words = if reacts_to.is_some() || deletes.is_some() {
        Vec::new()
    } else {
        crate::record::bake::mentions(&words)
    };
    for named in named_in_words {
        let named_hex = hex::encode(named);
        if named_hex == root_hex || mentions.contains(&named) {
            continue;
        }
        if head.trusted_only
            && !crate::idface::seal_admits(state, author_hex, &hex::encode(doc), &named_hex, None)
                .await
        {
            continue;
        }
        // A group room's bell rings for its members only, for the same reason.
        if let Some(group) = &group {
            if !crate::roster::is_member(state, group, &named_hex).await {
                continue;
            }
        }
        mentions.push(named);
    }
    // In a private chat every word is addressed to the other person (CHAT.md, ruling 12;
    // Curtis, 2026-09-20, having opened one the other side never heard about): the line
    // names them whether or not the words do, so the room-mention notice knocks on their
    // door. That road is the one the follow-edge rule exempts - no fold reads a room chain -
    // and it is the only one that does not wait on a key arriving or a journal filling.
    // A reaction, an edit, a delete and a moderation notice ring nobody.
    if head.im && notice.is_none() && reacts_to.is_none() && edits.is_none() && deletes.is_none() {
        if let Some(other) = im_other(state, root_hex, author_hex, doc).await {
            if let Some(other) = crate::pubkey::decode(&other) {
                if !mentions.contains(&other) {
                    mentions.push(other);
                }
            }
        }
    }
    mentions.truncate(ChatMessage::MAX_MENTIONS);
    tracing::debug!(room = %hex::encode(doc), named = mentions.len(), "room message names people");
    let (body, sealed) = match key {
        Some(key) => (crate::record::private::seal_post_body(&key, words.as_bytes())?, true),
        None => (words.into_bytes(), false),
    };
    let payload = ChatMessage {
        room_author: author,
        body,
        sealed,
        refs,
        mentions: mentions.clone(),
        reacts_to,
        retracts,
        edits,
        notice,
        // A line or an edit carries it; a reaction and a take-back are no line of talk.
        made_with: made_with
            .filter(|_| reacts_to.is_none() && retracts.is_none())
            .map(str::to_string),
    }
    .encode()
    .map_err(|e| AppError::Internal(anyhow!("encoding a chat message: {e}")))?;
    let signed = crate::record::imaol::append_on(
        data.db(),
        data.signer(),
        service::CHAT,
        Some(*doc),
        entry_type::CHAT_MESSAGE,
        Payload::Inline(payload),
    )
    .await?;
    let seq = signed.entry().seq;
    let said_ms = signed.entry().timestamp_ms;
    // Fold it into the memo now - the speaker's own page shows the words at once - then
    // publish it on the room's topic (ruling 5: append first, publish after) and push the
    // chain to the creator's node, the room's directory of record. The publish is DETACHED
    // (Curtis, 2026-09-29, the first real-internet test: the other side saw a line seconds
    // before the person who said it did): over the real network the topic's send can take
    // seconds, and the speaker's page waits for this answer before it redraws - so the words
    // were on the creator's screen before their own. This node's own sockets are told at once
    // inside the spawned send, before any network.
    crate::fold::fold_now(state, root_hex).await;
    {
        let (state, doc, root_hex, bytes) =
            (state.clone(), *doc, root_hex.to_string(), signed.bytes().to_vec());
        tokio::spawn(async move { broadcast_entry(&state, &doc, &root_hex, &bytes).await });
    }
    // The bells (slice 6): one envelope per persona named, the message as evidence, knocked
    // eagerly - the mention's own road, under the room's door at the far end.
    if !mentions.is_empty() {
        let named: Vec<(String, ringtome_proto::SignedEntry)> =
            mentions.iter().map(|m| (hex::encode(m), signed.clone())).collect();
        crate::outbox::queue_notices(
            state,
            data,
            root_hex,
            named,
            ringtome_proto::deliver::notice_kind::ROOM_MENTION,
        )
        .await;
    }
    let push_state = state.clone();
    let (push_root, push_author, push_doc) = (root_hex.to_string(), author_hex.to_string(), *doc);
    tokio::spawn(async move {
        push_room(&push_state, &push_root, &push_author, &push_doc).await;
    });
    Ok((seq, said_ms))
}

/// The say's bake (ruling 11): the private media the words embed become public twins - in a
/// sealed room, sealed under the room's key with the room post as the seal's holder, so
/// admission to the room is admission to the picture and nothing new is granted - the
/// references are rewritten to them, and the message's refs are what was baked, as
/// `bake::publish` does for a post. Media from the open web rides as its own address (Curtis,
/// 2026-10-18: a room moves at a good clip, and link rot matters less there): no bake, no
/// refs, and the reader's veil (js/pure/chatveil.js) keeps a stranger's from loading unasked.
#[allow(clippy::too_many_arguments)]
async fn bake_words(
    state: &AppState,
    data: &Store,
    root_hex: &str,
    author: &[u8; 32],
    doc: &[u8; 16],
    head: &ringtome_proto::registry::DocHeaderPlain,
    key: Option<[u8; 32]>,
    // A group's room (plans/GROUP_ROOMS.md): its pictures become the group's media documents, on
    // the speaker's lane for the group, never public twins.
    group: Option<&ringtome_proto::roster::GroupId>,
    words: &str,
) -> Result<(String, Vec<[u8; 16]>), AppError> {
    use crate::record::bake::MediaRef;
    let refs = crate::record::bake::media_refs(words, root_hex);
    if refs.is_empty() {
        // Its links made fit all the same (`public_links`): a line names no notebook either.
        return Ok((crate::record::bake::public_links(words, root_hex), Vec::new()));
    }
    if refs.len() > ringtome_proto::DocHeaderPlain::MAX_REFS {
        return Err(AppError::BadRequest(crate::msg!(
            "chat.a-message-embeds-too-many-documents",
            "this message embeds {count} documents, but one message may carry {cap}",
            count = refs.len(),
            cap = ringtome_proto::DocHeaderPlain::MAX_REFS
        )));
    }
    let docs = data.documents();
    let seal_of = key.map(|_| (*author, *doc));
    let mut swaps: Vec<(String, String)> = Vec::new();
    let mut baked: Vec<[u8; 16]> = Vec::new();
    // What the words embed, read as every publish reads them (record::bake `embeds`, plans/
    // ONE_PUBLISH.md slice 4): the links made fit, the rights fence, and a picture that names
    // nothing - not the speaker's, not in this build - left out and the rest said (Curtis,
    // 2026-09-29: better than refusing the whole line).
    let crate::record::bake::Embeds { body: words, refs, missing } =
        crate::record::bake::embeds(state, data, root_hex, words).await?;
    let words = words.as_str();
    // A group room's pictures, priced as a group post's are (their sources' blobs).
    let mut blobs: Vec<[u8; 32]> = Vec::new();
    for r in &refs {
        let MediaRef::PrivateDoc { target, doc_id: media } = r else { continue };
        if missing.contains(target) {
            continue;
        }
        // One of the app's own pictures - a built-in sticker, most likely - is filed as the
        // speaker's first (`builtin::adopt`). A reaction is a click, not a draft with a poll
        // behind it, so the say waits out the copy here: a worker pass or two, once per
        // persona per picture.
        if crate::builtin::get(media).is_some() {
            let mut ready = crate::builtin::adopt(state, data, root_hex, media).await?;
            for _ in 0..60 {
                if ready {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                ready = crate::builtin::adopt(state, data, root_hex, media).await?;
            }
            if !ready {
                return Err(AppError::BadRequest(crate::msg!(
                    "chat.that-media-is-still-being-prepared",
                    "that media is still being prepared, so say it again in a moment"
                )));
            }
        }
        if !docs.media_bytes_present(media).await? {
            return Err(AppError::BadRequest(crate::msg!(
                "chat.that-media-is-still-being-prepared",
                "that media is still being prepared, so say it again in a moment"
            )));
        }
        if let Some(group) = group {
            if let Some(hash) =
                docs.one(media).await?.and_then(|d| d.display_head().map(|h| h.header.file_hash))
            {
                blobs.push(hash);
            }
            let (minted, fmt, anim) =
                crate::roster::room_media(state, data, root_hex, group, doc, media).await?;
            swaps.push((
                target.clone(),
                crate::roster::room_media_target(
                    group,
                    &minted,
                    fmt,
                    anim || crate::record::bake::spelled_loop(target),
                ),
            ));
            if !baked.contains(&minted) {
                baked.push(minted);
            }
            continue;
        }
        let (public, fmt, anim) = docs.bake_private_media(media, key, seal_of, head.onward).await?;
        swaps.push((
            target.clone(),
            crate::record::bake::public_media_target(
                root_hex,
                &public,
                fmt,
                anim || crate::record::bake::spelled_loop(target),
            ),
        ));
        if !baked.contains(&public) {
            baked.push(public);
        }
    }
    // The budget, as every publish prices it: a group's pictures by their sources' blobs.
    if group.is_none() {
        crate::record::bake::media_budget(state, data, &baked).await?;
    } else {
        crate::record::bake::media_budget_of(state, &blobs).await?;
    }
    let words =
        crate::record::bake::drop_embeds(&crate::record::bake::rewrite(words, &swaps), &missing);
    if words.is_empty() {
        return Err(AppError::BadRequest(crate::msg!(
            "chat.that-picture-isnt-here-any-more",
            "that picture isn't here any more"
        )));
    }
    Ok((words, baked))
}

/// A message's media is this node's to hold while the message is (ruling 11): cover rows
/// keyed by the message's hash, the twins wanted from the creator's node first - the
/// archive holds them - and the speaker's own nodes after. Never for a hosted speaker,
/// whose twins sit on their own chain here.
async fn cover_message(
    state: &AppState,
    room_author: &str,
    speaker: &str,
    hash_hex: &str,
    refs: &[[u8; 16]],
) {
    let mut origins: Vec<String> = Vec::new();
    if !crate::identity::is_hosted(&state.node_db, room_author).await.unwrap_or(false) {
        origins.push(room_author.to_string());
    }
    if speaker != room_author {
        origins.push(speaker.to_string());
    }
    crate::fragments::cover_for_message(state, &origins, speaker, hash_hex, refs).await;
}

/// The room's key for this reader, through the onward hop when one brought it here (Contact
/// tags, ruling 7): the sharer's node holds the key and releases it to the people they
/// trust, so a room somebody passed along opens for its reader. A chat line's report carries it
/// (reports.rs).
pub(crate) async fn room_key(
    state: &AppState,
    author_hex: &str,
    doc: &[u8; 16],
    viewer_hex: &str,
) -> Option<[u8; 32]> {
    let via =
        crate::fanout::introducer(&state.node_db, viewer_hex, author_hex, &hex::encode(doc)).await;
    crate::idface::key_for(state, author_hex, doc, viewer_hex, via.as_deref()).await
}

/// `held_count`, less what the muted said: what a card's "and N more" may honestly say
/// once a mute stands.
async fn held_count_unmuted(
    state: &AppState,
    author_hex: &str,
    doc_hex: &str,
    ceiling: i64,
    muted: &std::collections::HashSet<String>,
) -> i64 {
    let cap = ringtome_proto::fragment::MAX_ROOM_HISTORY_TOTAL as i64 + 1;
    let marks: Vec<String> = (0..muted.len()).map(|i| format!("?{}", i + 5)).collect();
    let sql = format!(
        "SELECT COUNT(*) FROM (SELECT 1 FROM room_messages
           WHERE room_author = ?1 AND room_doc = ?2 AND said_ms < ?3 AND deleted = 0
             AND speaker_root NOT IN ({}) LIMIT ?4)",
        marks.join(",")
    );
    let mut params: Vec<turso::Value> = vec![
        turso::Value::Text(author_hex.to_string()),
        turso::Value::Text(doc_hex.to_string()),
        turso::Value::Integer(ceiling),
        turso::Value::Integer(cap),
    ];
    params.extend(muted.iter().map(|m| turso::Value::Text(m.clone())));
    state.node_db.fetch_optional::<(i64,)>(&sql, params).await.ok().flatten().map_or(0, |(n,)| n)
}

/// Who the room's creator has muted (CHAT.md, ruling 8): their own present `mute` labels on
/// the room post, each naming a persona - the settled wish's shape, travelling with the post
/// like every label, sealed with it when the room is sealed and opened here for a reader the
/// seal admits. Honoured by this node for every surface it serves, which is what "honoured
/// by every honest client" means from the inside.
pub async fn muted_in(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc_hex: &str,
) -> std::collections::HashSet<String> {
    // A group's room is moderated by its owners (plans/GROUP_ROOMS.md): their mutes and the
    // creator's, said on the group's lanes.
    if let Some(doc) = hex_doc(doc_hex) {
        if let Some(room) = crate::roster::room_of(state, author_hex, doc_hex).await {
            return crate::roster::room_mutes(state, &room.group, author_hex, &doc).await;
        }
    }
    // A deputy's mute is the creator's (ruling 8): the creator said whose word counts, and
    // this reads both lists off the same post. The creator is never muted in their own room,
    // whoever says otherwise.
    let deputies = deputies_in(state, viewer_hex, author_hex, doc_hex).await;
    let mut muted = labels_by(state, viewer_hex, author_hex, doc_hex, MUTE_KEY, |annotator| {
        annotator == author_hex || deputies.contains(annotator)
    })
    .await;
    muted.remove(author_hex);
    muted
}

/// The label a mute is said as.
pub const MUTE_KEY: &str = "mute";
/// ...and the one that says who may say it (CHAT.md, ruling 8's moderators list, which
/// Curtis calls deputies, 2026-09-20): the creator's own label naming a persona whose mutes
/// count as the creator's. Only the creator deputizes; a deputy cannot pass the badge on.
pub const DEPUTY_KEY: &str = "deputy";

/// The room's deputies: the creator's own `deputy` labels, read like every label.
pub async fn deputies_in(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc_hex: &str,
) -> std::collections::HashSet<String> {
    // Nobody is deputized in a group's room (Curtis, 2026-10-16): its owners moderate it.
    if crate::roster::room_of(state, author_hex, doc_hex).await.is_some() {
        return Default::default();
    }
    labels_by(state, viewer_hex, author_hex, doc_hex, DEPUTY_KEY, |annotator| {
        annotator == author_hex
    })
    .await
}

/// Whether this persona may mute in this room: its creator, or one of their deputies - or, in a
/// group's room, an owner of the group (Curtis, 2026-10-16: "Group owners should be mods in every
/// room").
pub async fn may_moderate(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc_hex: &str,
) -> bool {
    if let Some(room) = crate::roster::room_of(state, author_hex, doc_hex).await {
        return viewer_hex == author_hex
            || crate::roster::is_owner(state, &room.group, viewer_hex).await;
    }
    viewer_hex == author_hex
        || deputies_in(state, viewer_hex, author_hex, doc_hex).await.contains(viewer_hex)
}

fn hex_doc(doc_hex: &str) -> Option<[u8; 16]> {
    hex::decode(doc_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
}

/// The values of one label on the room post, by annotators the caller vouches for.
async fn labels_by(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc_hex: &str,
    key: &str,
    said_by: impl Fn(&str) -> bool,
) -> std::collections::HashSet<String> {
    let known = crate::annotations::for_posts(
        state,
        &[(author_hex.to_string(), doc_hex.to_string())],
        Some(viewer_hex),
    )
    .await
    .unwrap_or_default();
    known
        .get(&(author_hex.to_string(), doc_hex.to_string()))
        .map(|list| {
            list.iter()
                .filter(|a| a.key == key && said_by(&a.annotator))
                .map(|a| a.value.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// A line and the lines around it, for its report (reports.rs `transcript_of`): who said it, and -
/// in the order they were said - up to `before` lines before it, the line, and up to `after`
/// after, none deleted, each `(speaker, entry hash, newest edit's hash)`. `None` when this node
/// holds no such line.
#[allow(clippy::type_complexity)]
pub(crate) async fn lines_around(
    state: &AppState,
    author_hex: &str,
    doc_hex: &str,
    hash: &[u8; 32],
    before: i64,
    after: i64,
) -> Result<Option<(String, Vec<(String, Vec<u8>, Option<Vec<u8>>)>)>> {
    type Line = (String, Vec<u8>, Option<Vec<u8>>);
    let line: Option<(String, i64, Option<Vec<u8>>)> = state
        .node_db
        .fetch_optional(
            "SELECT speaker_root, said_ms, edit_hash FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND entry_hash = ?3 AND deleted = 0",
            (author_hex, doc_hex, hash.to_vec()),
        )
        .await
        .context("reading a reported line")?;
    let Some((speaker, said_ms, edit)) = line else { return Ok(None) };
    let mut earlier: Vec<Line> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, entry_hash, edit_hash FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND entry_hash != ?3 AND said_ms <= ?4
                 AND deleted = 0
             ORDER BY said_ms DESC, seq DESC LIMIT ?5",
            (author_hex, doc_hex, hash.to_vec(), said_ms, before),
        )
        .await
        .context("reading a reported line's room")?;
    earlier.reverse();
    let later: Vec<Line> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, entry_hash, edit_hash FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND entry_hash != ?3 AND said_ms >= ?4
                 AND deleted = 0
             ORDER BY said_ms ASC, seq ASC LIMIT ?5",
            (author_hex, doc_hex, hash.to_vec(), said_ms, after),
        )
        .await
        .context("reading a reported line's room")?;
    let mut rows = earlier;
    rows.push((speaker.clone(), hash.to_vec(), edit));
    rows.extend(later);
    Ok(Some((speaker, rows)))
}

/// Whether the room is sealed: its reactions are sealed too, and stacking them wants the key.
pub(crate) async fn head_sealed(state: &AppState, author_hex: &str, doc: &[u8; 16]) -> bool {
    room_head(state, author_hex, doc).await.is_some_and(|(h, _)| h.trusted_only)
}

/// Is this node the room's archivist (CHAT.md, ruling 6): the creator's node, which keeps its
/// own rooms whole without being asked, or one whose operator pressed full-sync?
pub async fn archivist_here(state: &AppState, author_hex: &str, doc_hex: &str) -> bool {
    if crate::identity::is_hosted(&state.node_db, author_hex).await.unwrap_or(false) {
        return true;
    }
    // Both sides of an IM keep the whole conversation (CHAT.md, ruling 12; Curtis,
    // 2026-09-20): a room sealed to one person is held by nobody but the pair, so a node
    // that holds this room at all is one of theirs, and neither half of a two-person
    // record is a cache to be trimmed.
    if let Ok(Ok(doc)) = hex::decode(doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice())) {
        if is_im(state, author_hex, &doc).await {
            return true;
        }
    }
    archived(&state.node_db, author_hex, doc_hex).await.unwrap_or(false)
}

/// Does this node keep a room whole (ruling 6), judged from the node database alone - the sync
/// gate holds no `AppState`: the creator is hosted here, or the operator pressed full-sync. An
/// unknown room or a failed read answers yes, because the gate asks this before dropping held
/// history, and keeping rows a cache could have dropped is the cheap mistake.
pub(crate) async fn kept_whole_here(node_db: &Db, instance: &[u8; 16]) -> bool {
    let Ok(Some(author)) = room_author_of(node_db, instance).await else { return true };
    if crate::identity::is_hosted(node_db, &author).await.unwrap_or(true) {
        return true;
    }
    archived(node_db, &author, &hex::encode(instance)).await.unwrap_or(true)
}

/// The full-sync mark (ruling 6).
pub async fn archived(node_db: &Db, author_hex: &str, doc_hex: &str) -> Result<bool> {
    let row: Option<(i64,)> = node_db
        .fetch_optional(
            "SELECT since_ms FROM room_archives WHERE room_author = ?1 AND room_doc = ?2",
            (author_hex, doc_hex),
        )
        .await
        .context("reading a room's archive mark")?;
    Ok(row.is_some())
}

/// Press or release full-sync on a room (ruling 6): marked, the room is never pruned here;
/// released, the budget applies again on the next fold.
pub async fn set_archived(node_db: &Db, author_hex: &str, doc_hex: &str, on: bool) -> Result<()> {
    if on {
        node_db
            .execute(
                "INSERT OR IGNORE INTO room_archives (room_author, room_doc, since_ms) VALUES (?1, ?2, ?3)",
                (author_hex, doc_hex, crate::clock::now_ms()),
            )
            .await
            .context("marking a room archived")?;
    } else {
        node_db
            .execute(
                "DELETE FROM room_archives WHERE room_author = ?1 AND room_doc = ?2",
                (author_hex, doc_hex),
            )
            .await
            .context("releasing a room's archive mark")?;
    }
    Ok(())
}

/// How many messages this node holds of a room, before its close if closed, capped at the
/// wire's ceiling - a card's "and N more" (Curtis, 2026-09-18).
async fn held_count(state: &AppState, author_hex: &str, doc_hex: &str, ceiling: i64) -> i64 {
    let cap = ringtome_proto::fragment::MAX_ROOM_HISTORY_TOTAL as i64 + 1;
    state
        .node_db
        .fetch_optional::<(i64,)>(
            "SELECT COUNT(*) FROM (SELECT 1 FROM room_messages
               WHERE room_author = ?1 AND room_doc = ?2 AND said_ms < ?3 AND deleted = 0 LIMIT ?4)",
            (author_hex, doc_hex, ceiling, cap),
        )
        .await
        .ok()
        .flatten()
        .map_or(0, |(n,)| n)
}

/// The archive's answer (ruling 6): `(speaker root, signed entry)` for the room's messages
/// said before `before_ms`, newest first - the entries themselves off each speaker's chain
/// as this node holds it, for a dialer the room admits (the directory's own gate) - and
/// how many the room holds here, capped.
/// user-db open 4 of 5 (tests/conventions.rs): one per speaker on the page.
#[allow(clippy::too_many_arguments)]
pub async fn answer_room_history(
    state: &AppState,
    conn: &iroh::endpoint::Connection,
    author: &[u8; 32],
    doc: &[u8; 16],
    for_root: &[u8; 32],
    before_ms: u64,
    limit: u64,
    key_proof: Option<[u8; 32]>,
) -> (Vec<([u8; 32], Vec<u8>)>, u64) {
    let author_hex = hex::encode(author);
    let doc_hex = hex::encode(doc);
    let Some((head, _)) = room_head(state, &author_hex, doc).await else { return (Vec::new(), 0) };
    if head.format != Some(ringtome_proto::registry::doc_format::ROOM) {
        return (Vec::new(), 0);
    }
    if !fragment_door_admits(state, conn, &head, &author_hex, doc, for_root, key_proof).await {
        return (Vec::new(), 0);
    }
    let ceiling = closed_at(state, &author_hex, doc).await.unwrap_or(i64::MAX);
    let total = held_count(state, &author_hex, &doc_hex, ceiling).await as u64;
    let limit = limit.clamp(1, ringtome_proto::fragment::MAX_ROOM_HISTORY_LIMIT) as i64;
    let before = i64::try_from(before_ms).unwrap_or(i64::MAX);
    let rows: Vec<(String, Vec<u8>)> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, entry_hash FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms < ?3 AND deleted = 0
             ORDER BY said_ms DESC, seq DESC LIMIT ?4",
            (author_hex.as_str(), doc_hex.as_str(), before, limit),
        )
        .await
        .unwrap_or_default();
    // A page's edits ride with it (slice 8): the newest edit entry of each edited line.
    let edits: Vec<(String, Vec<u8>)> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, edit_hash FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms < ?3 AND deleted = 0 AND edit_hash IS NOT NULL
             ORDER BY said_ms DESC, seq DESC LIMIT ?4",
            (author_hex.as_str(), doc_hex.as_str(), before, limit),
        )
        .await
        .unwrap_or_default();
    // The page's reactions ride with it (slice 9): the stacks under a line the reader
    // does not keep come from the archive too.
    let mut rows = rows;
    let targets: Vec<Vec<u8>> = rows.iter().map(|(_, h)| h.clone()).collect();
    rows.extend(edits);
    for chunk in targets.chunks(200) {
        let marks: Vec<String> = (0..chunk.len()).map(|i| format!("?{}", i + 3)).collect();
        let sql = format!(
            "SELECT speaker_root, entry_hash FROM room_reactions
             WHERE room_author = ?1 AND room_doc = ?2 AND withdrawn = 0 AND target_hash IN ({})",
            marks.join(",")
        );
        let mut params: Vec<turso::Value> =
            vec![turso::Value::Text(author_hex.clone()), turso::Value::Text(doc_hex.clone())];
        params.extend(chunk.iter().map(|h| turso::Value::Blob(h.clone())));
        if let Ok(more) = state.node_db.fetch_all::<(String, Vec<u8>)>(&sql, params).await {
            rows.extend(more);
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut dbs: HashMap<String, Db> = HashMap::new();
    for (speaker, hash) in rows {
        let Some(root) = crate::pubkey::decode(&speaker) else { continue };
        if !dbs.contains_key(&speaker) {
            match state.user_dbs.get(&speaker).await {
                Ok(Some(db)) => {
                    dbs.insert(speaker.clone(), db);
                }
                _ => continue,
            }
        }
        let Some(db) = dbs.get(&speaker) else { continue };
        let Ok(hash) = <[u8; 32]>::try_from(hash.as_slice()) else { continue };
        if let Ok(Some(entry)) = crate::record::imaol::entry_by_hash(db, &hash).await {
            out.push((root, entry.bytes().to_vec()));
        }
    }
    (out, total)
}

/// The reader's road to the archive (ruling 6): older messages than this node keeps, asked
/// of the creator's node, each entry verified here - the signature, the room it names -
/// and its attribution checked against the speaker's key tree as this node holds it; an
/// entry whose speaker this node knows nothing of is dropped, never shown on a stranger's
/// word. Served, not kept: the budget stays the budget.
/// user-db open 5 of 5 (tests/conventions.rs): the attribution check, one per speaker.
async fn archive_history(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
    before_ms: i64,
    limit: i64,
) -> (Vec<(String, ringtome_proto::SignedEntry)>, i64) {
    let Some(author) = crate::pubkey::decode(author_hex) else { return (Vec::new(), 0) };
    let Some(for_root) = crate::pubkey::decode(viewer_hex) else { return (Vec::new(), 0) };
    // Raced, staggered (net::race, 2026-10-31): the reader scrolling back waits on this, and a dark
    // creator endpoint used to cost the next its whole connect timeout. One round trip, so the
    // asks race whole.
    let room = *doc;
    let (before, limit) = (before_ms.max(0) as u64, limit as u64);
    let won = crate::net::race::first(
        creator_endpoints(state, author_hex).await,
        crate::net::race::STAGGER,
        |endpoint| {
            let state = state.clone();
            async move {
                crate::net::fragment::fetch_room_history(
                    &state, &endpoint, &author, &room, &for_root, before, limit,
                )
                .await
                .map_err(|e| tracing::debug!(endpoint = %endpoint, error = ?e, "room history ask failed"))
                .ok()
            }
        },
    )
    .await;
    let Some((_, (items, total))) = won else { return (Vec::new(), 0) };
    let mut trees: HashMap<String, Option<ringtome_proto::Crown>> = HashMap::new();
    let mut out = Vec::with_capacity(items.len());
    for (root, bytes) in items {
        let root_hex = hex::encode(root);
        let Ok(signed) = ringtome_proto::SignedEntry::decode(&bytes) else { continue };
        if signed.verify().is_err() {
            continue;
        }
        let entry = signed.entry();
        if entry.chain.service != service::CHAT
            || entry.chain.instance != Some(*doc)
            || entry.entry_type != entry_type::CHAT_MESSAGE
        {
            continue;
        }
        let Payload::Inline(payload) = &entry.payload else { continue };
        let Ok(msg) = ChatMessage::decode(payload) else { continue };
        if msg.room_author != author {
            continue;
        }
        if !trees.contains_key(&root_hex) {
            let tree = match state.user_dbs.get(&root_hex).await {
                Ok(Some(db)) => crate::record::imaol::load_key_tree(&db, &root_hex).await.ok(),
                _ => None,
            };
            trees.insert(root_hex.clone(), tree);
        }
        let Some(Some(tree)) = trees.get(&root_hex) else { continue };
        if tree.status(&entry.chain.author) != ringtome_proto::KeyStatus::Active {
            continue;
        }
        out.push((root_hex, signed));
    }
    (out, total as i64)
}

/// When a line was said, by its hash: what turns a line's address into the page it sits on
/// (Curtis, 2026-09-20). `None` when this computer does not hold that line.
pub async fn said_at(
    state: &AppState,
    author_hex: &str,
    doc_hex: &str,
    hash: &[u8; 32],
) -> Option<i64> {
    state
        .node_db
        .fetch_optional::<(i64,)>(
            "SELECT said_ms FROM room_messages WHERE room_author = ?1 AND room_doc = ?2 AND entry_hash = ?3",
            (author_hex, doc_hex, hash.to_vec()),
        )
        .await
        .ok()
        .flatten()
        .map(|(ms,)| ms)
}

/// A plain-words match, as the database hands it back: `(room author, room, speaker, hash,
/// said_ms, words)`.
type PlainHit = (String, String, String, Vec<u8>, i64, Vec<u8>);

/// A line as a search reads it off the memo: `(speaker, hash, said_ms, words, sealed)`.
type SearchRow = (String, Vec<u8>, i64, Vec<u8>, i64);

/// One line a search found.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Hit {
    pub author: String,
    pub doc_id: String,
    pub title: String,
    pub hash: String,
    pub said_ms: i64,
    pub speaker: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_name: Option<String>,
    pub words: String,
}

/// What a search needs to know about a room, asked once: its header (the title a hit wears,
/// and the seal's own word) and who is muted in it. `None` when this persona may not read it.
type RoomVerdict = (ringtome_proto::registry::DocHeaderPlain, std::collections::HashSet<String>);

async fn room_verdict(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc_hex: &str,
) -> Option<RoomVerdict> {
    let doc = hex::decode(doc_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())?;
    let (head, _) = room_head(state, author_hex, &doc).await?;
    if head.format != Some(ringtome_proto::registry::doc_format::ROOM) {
        return None;
    }
    // The room's own door decides, as it does everywhere else: a group's, its roster.
    if let Some(group) = room_group(state, author_hex, &doc).await {
        if !crate::roster::is_member(state, &group, viewer_hex).await {
            return None;
        }
    } else if head.trusted_only && author_hex != viewer_hex {
        let via = crate::fanout::introducer(&state.node_db, viewer_hex, author_hex, doc_hex).await;
        if !crate::idface::seal_admits(state, author_hex, doc_hex, viewer_hex, via.as_deref()).await
        {
            return None;
        }
    }
    let muted = muted_in(state, viewer_hex, author_hex, doc_hex).await;
    Some((head, muted))
}

/// The newest lines searched in a SEALED room. The honest bound, and only here: a sealed
/// line must be opened before it can be read at all, so those rooms are walked one at a
/// time with the room's key in hand. Open rooms are matched by the database itself, across
/// every room at once, so nothing is skipped for being old (Curtis, 2026-09-20: a line he
/// could read on the floor was missed by a search that only looked at recent rooms).
const SEARCH_DEPTH: i64 = 4_000;
/// Lines handed back, at most.
const SEARCH_HITS: usize = 60;
/// Rows the plain-words pass may match before it stops looking.
const SEARCH_SCAN: i64 = 500;

/// Search every conversation this persona may read (Curtis, 2026-09-20): the words as they
/// were said, matched without regard for case, newest first. Sealed rooms open with the key
/// this node holds for them and stay shut without it; a muted speaker's lines are no more
/// searchable than they are readable; a deleted line is gone here too, and an edited one
/// matches its newest words. Given a group, only its rooms (Curtis, 2026-10-18: a group's page
/// searches its chats with its posts).
pub async fn search(
    state: &AppState,
    viewer_hex: &str,
    needle: &str,
    group: Option<&ringtome_proto::roster::GroupId>,
    limit: usize,
) -> Result<Vec<Hit>, AppError> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let mut hits: Vec<Hit> = Vec::new();
    // No group is every room; a group, the rooms the node holds as its.
    let in_group = group.map(|g| g.to_vec()).unwrap_or_default();
    // Rooms whose words are in the clear: the database matches them itself, every room at
    // once, newest first.
    let plain: Vec<PlainHit> = state
        .node_db
        .fetch_all(
            "SELECT room_author, room_doc, speaker_root, entry_hash, said_ms, COALESCE(edit_body, body)
             FROM room_messages
             WHERE deleted = 0 AND notice_kind IS NULL
               AND (CASE WHEN edit_body IS NULL THEN sealed ELSE edit_sealed END) = 0
               AND instr(lower(CAST(COALESCE(edit_body, body) AS TEXT)), ?1) > 0
               AND (length(?3) = 0 OR EXISTS (SELECT 1 FROM group_rooms g
                    WHERE g.room_author = room_messages.room_author
                      AND g.room_doc = room_messages.room_doc AND g.group_id = ?3))
             ORDER BY said_ms DESC, seq DESC LIMIT ?2",
            (needle.as_str(), SEARCH_SCAN, in_group.clone()),
        )
        .await
        .context("searching the rooms held here")
        .map_err(AppError::Internal)?;
    // ...and the sealed ones, which must be opened to be read: one room at a time, with its
    // key, newest lines first.
    let sealed_rooms: Vec<(String, String)> = state
        .node_db
        .fetch_all(
            "SELECT room_author, room_doc FROM room_messages
             WHERE (CASE WHEN edit_body IS NULL THEN sealed ELSE edit_sealed END) = 1
               AND (length(?1) = 0 OR EXISTS (SELECT 1 FROM group_rooms g
                    WHERE g.room_author = room_messages.room_author
                      AND g.room_doc = room_messages.room_doc AND g.group_id = ?1))
             GROUP BY room_author, room_doc ORDER BY MAX(said_ms) DESC",
            (in_group,),
        )
        .await
        .context("listing the sealed rooms to search")
        .map_err(AppError::Internal)?;

    // One verdict per room, asked once: may this persona read it at all, and who is muted
    // in it.
    let mut rooms: HashMap<(String, String), Option<RoomVerdict>> = HashMap::new();

    for (author_hex, doc_hex, speaker, hash, said_ms, body) in plain {
        let at = (author_hex.clone(), doc_hex.clone());
        if !rooms.contains_key(&at) {
            let verdict = room_verdict(state, viewer_hex, &author_hex, &doc_hex).await;
            rooms.insert(at.clone(), verdict);
        }
        let Some(Some((head, muted))) = rooms.get(&at) else { continue };
        if muted.contains(&speaker) {
            continue;
        }
        let Ok(words) = String::from_utf8(body) else { continue };
        hits.push(Hit {
            author: author_hex,
            doc_id: doc_hex,
            title: head.title.clone(),
            hash: hex::encode(hash),
            said_ms,
            speaker,
            speaker_name: None,
            words,
        });
    }

    // The sealed rooms this persona may read, and then their keys, a few at once
    // (net::race::each, 2026-10-31): a key not held here is asked of the key lane, and the
    // search waits on every one.
    let mut readable: Vec<(String, String, [u8; 16])> = Vec::new();
    for (author_hex, doc_hex) in sealed_rooms {
        let at = (author_hex.clone(), doc_hex.clone());
        if !rooms.contains_key(&at) {
            let verdict = room_verdict(state, viewer_hex, &author_hex, &doc_hex).await;
            rooms.insert(at.clone(), verdict);
        }
        let Ok(Ok(doc)) = hex::decode(&doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
            continue;
        };
        if matches!(rooms.get(&at), Some(Some(_))) {
            readable.push((author_hex, doc_hex, doc));
        }
    }
    let viewer = viewer_hex.to_string();
    let keyed = crate::net::race::each(readable, crate::net::race::AT_ONCE, |(author, _, doc)| {
        let (state, author, doc, viewer) = (state.clone(), author.clone(), *doc, viewer.clone());
        async move { room_key(&state, &author, &doc, &viewer).await }
    })
    .await;
    for ((author_hex, doc_hex, _), key) in keyed {
        let Some(key) = key else { continue };
        let at = (author_hex.clone(), doc_hex.clone());
        let Some(Some((head, muted))) = rooms.get(&at).cloned() else { continue };
        let rows: Vec<SearchRow> = state
            .node_db
            .fetch_all(
                "SELECT speaker_root, entry_hash, said_ms,
                        COALESCE(edit_body, body), CASE WHEN edit_body IS NULL THEN sealed ELSE edit_sealed END
                 FROM room_messages
                 WHERE room_author = ?1 AND room_doc = ?2 AND deleted = 0 AND notice_kind IS NULL
                 ORDER BY said_ms DESC, seq DESC LIMIT ?3",
                (author_hex.as_str(), doc_hex.as_str(), SEARCH_DEPTH),
            )
            .await
            .context("reading a sealed room to search it")
            .map_err(AppError::Internal)?;
        for (speaker, hash, said_ms, body, sealed) in rows {
            if muted.contains(&speaker) {
                continue;
            }
            let words = if sealed != 0 {
                crate::record::private::open_post_body(&body, &key)
                    .and_then(|b| String::from_utf8(b).ok())
            } else {
                String::from_utf8(body).ok()
            };
            let Some(words) = words else { continue };
            if !words.to_lowercase().contains(&needle) {
                continue;
            }
            hits.push(Hit {
                author: author_hex.clone(),
                doc_id: doc_hex.clone(),
                title: head.title.clone(),
                hash: hex::encode(hash),
                said_ms,
                speaker,
                speaker_name: None,
                words,
            });
        }
    }

    hits.sort_by_key(|h| std::cmp::Reverse(h.said_ms));
    hits.truncate(limit.clamp(1, SEARCH_HITS));
    let speakers: Vec<String> = hits.iter().map(|h| h.speaker.clone()).collect();
    let bylines = crate::profiles::bylines(&state.node_db, &speakers).await.unwrap_or_default();
    for hit in hits.iter_mut() {
        hit.speaker_name = bylines.get(&hit.speaker).and_then(|b| b.name.clone());
    }
    Ok(hits)
}

/// The room's recent history, newest first, as this node holds it - every speaker's chain
/// interleaved by claimed time (CHAT.md, ruling 3). A sealed message opens with the key the
/// reader may have; a closed room serves nothing said after the close (ruling 10). When
/// this node keeps only the budget and the page runs past it, the archive fills the rest
/// (ruling 6). Returns the page, whether the room is closed, whether more may lie beneath
/// it, and how many messages the room holds as best this node knows - its own memo, or
/// the archive's word when the archive was asked - capped at the wire's ceiling, so a card
/// can say "and N more" (Curtis, 2026-09-18) without syncing the conversation.
#[allow(clippy::too_many_arguments)]
pub async fn history(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
    before_ms: Option<i64>,
    limit: i64,
    // Landing on a line's address (Curtis, 2026-09-20): the conversation AROUND it, not the
    // page that ends at it - half the page behind it and half in front, so the floor reads
    // the way it reads anywhere else with that line in the middle of it.
    at_ms: Option<i64>,
) -> Result<(Vec<Message>, bool, bool, i64), AppError> {
    let doc_hex = hex::encode(doc);
    let closed = closed_at(state, author_hex, doc).await;
    let limit = limit.clamp(1, HISTORY_PAGE);
    let behind = if at_ms.is_some() { (limit + 1) / 2 } else { limit };
    type Row = (
        String,
        String,
        i64,
        i64,
        Vec<u8>,
        Vec<u8>,
        i64,
        i64,
        Option<i64>,
        Option<String>,
        Option<String>,
    );
    let before = before_ms.unwrap_or(i64::MAX);
    let ceiling = closed.map_or(before, |c| c.min(before));
    let mut rows: Vec<Row> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, speaker_leaf, seq, said_ms, entry_hash,
                    COALESCE(edit_body, body), CASE WHEN edit_body IS NULL THEN sealed ELSE edit_sealed END,
                    edit_hash IS NOT NULL, notice_kind, notice_subject, made_with
             FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms < ?3 AND deleted = 0
             ORDER BY said_ms DESC, seq DESC LIMIT ?4",
            (author_hex, doc_hex.as_str(), ceiling, behind),
        )
        .await
        .context("reading a room's history")
        .map_err(AppError::Internal)?;
    // ...and what was said after it, so a landing is a window rather than an ending.
    if at_ms.is_some() {
        let ahead: Vec<Row> = state
            .node_db
            .fetch_all(
                "SELECT speaker_root, speaker_leaf, seq, said_ms, entry_hash,
                        COALESCE(edit_body, body), CASE WHEN edit_body IS NULL THEN sealed ELSE edit_sealed END,
                        edit_hash IS NOT NULL, notice_kind, notice_subject, made_with
                 FROM room_messages
                 WHERE room_author = ?1 AND room_doc = ?2 AND said_ms >= ?3 AND deleted = 0
                 ORDER BY said_ms ASC, seq ASC LIMIT ?4",
                (author_hex, doc_hex.as_str(), ceiling, limit - behind),
            )
            .await
            .context("reading a room's history forward")
            .map_err(AppError::Internal)?;
        rows.extend(ahead);
        rows.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.2.cmp(&a.2)));
    }
    // Past what this node keeps: the archive (ruling 6). Asked only when the local page
    // came up short and this node is not the archivist itself - and never for the NEWEST page
    // (Curtis, 2026-09-29, timing a guest's floor over the real internet: every read of a room
    // with fewer lines than a page asked the creator's node first, 2.36s behind each line said,
    // while the creator's own node, the archivist, answered at once). The newest page is what
    // this node holds; the page's own pull brings the recent lines. A node holds every line up
    // to the room's budget, so the archive can hold older ones only when this node's memo is
    // full: then the page says there is more, and scrolling back asks the archive for it. A
    // node holding NOTHING of the room still asks - the feed's room card, for a reader who never
    // entered, has no other source.
    let newest_page = before_ms.is_none();
    let archivist = archivist_here(state, author_hex, &doc_hex).await;
    let mut more = rows.len() as i64 >= behind;
    let mut total = held_count(state, author_hex, &doc_hex, closed.unwrap_or(i64::MAX)).await;
    if newest_page && !archivist && !more {
        more = total >= room_budget() as i64;
    }
    let mut archived_reactions: Vec<(Vec<u8>, String, Vec<u8>, i64)> = Vec::new();
    if (rows.len() as i64) < limit && !archivist && (!newest_page || total == 0) {
        let oldest = rows.last().map(|r| r.3).unwrap_or(ceiling);
        let want = limit - rows.len() as i64;
        let held: std::collections::HashSet<Vec<u8>> = rows.iter().map(|r| r.4.clone()).collect();
        let (archived, archive_total) = crate::net::waited(
            "a room's archive",
            author_hex,
            archive_history(state, viewer_hex, author_hex, doc, oldest, want),
            |(lines, _)| if lines.is_empty() { "nothing" } else { "got lines" },
        )
        .await;
        total = total.max(archive_total);
        let mut lines_from_archive = 0i64;
        // An archived line's edits arrive beside it (slice 8): the newest stands in.
        let mut archived_edits: HashMap<Vec<u8>, (i64, Vec<u8>, i64)> = HashMap::new();
        // ...and what any edit was made with marks its line, as the fold's does (made_with.rs).
        let mut archived_marks: HashMap<Vec<u8>, String> = HashMap::new();
        for (root, signed) in archived {
            if held.contains(signed.hash().as_slice()) {
                continue;
            }
            let entry = signed.entry();
            let Payload::Inline(payload) = &entry.payload else { continue };
            let Ok(msg) = ChatMessage::decode(payload) else { continue };
            if let Some(target) = msg.reacts_to {
                if msg.retracts.is_none() {
                    archived_reactions.push((
                        target.to_vec(),
                        root,
                        msg.body,
                        i64::from(msg.sealed),
                    ));
                }
                continue;
            }
            if let Some(target) = msg.edits {
                if let Some(made_with) = &msg.made_with {
                    archived_marks.entry(target.to_vec()).or_insert_with(|| made_with.clone());
                }
                let slot = archived_edits.entry(target.to_vec()).or_insert((0, Vec::new(), 0));
                if entry.timestamp_ms > slot.0 {
                    *slot = (entry.timestamp_ms, msg.body, i64::from(msg.sealed));
                }
                continue;
            }
            if msg.retracts.is_some() || entry.timestamp_ms >= ceiling {
                continue;
            }
            lines_from_archive += 1;
            rows.push((
                root,
                hex::encode(entry.chain.author),
                entry.seq as i64,
                entry.timestamp_ms,
                signed.hash().to_vec(),
                msg.body,
                i64::from(msg.sealed),
                0,
                msg.notice.map(|(kind, _)| kind as i64),
                msg.notice.map(|(_, who)| hex::encode(who)),
                msg.made_with,
            ));
        }
        for row in rows.iter_mut() {
            if let Some((_, body, sealed)) = archived_edits.remove(&row.4) {
                row.5 = body;
                row.6 = sealed;
                row.7 = 1;
            }
            if row.10.is_none() {
                row.10 = archived_marks.remove(&row.4);
            }
        }
        more = lines_from_archive >= want;
        rows.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.2.cmp(&a.2)));
    }
    // The mute (ruling 8): a muted speaker's lines leave the floor, and the count with
    // them; the creator's own notice saying so stays, because the creator said it.
    let muted = muted_in(state, viewer_hex, author_hex, &doc_hex).await;
    if !muted.is_empty() {
        rows.retain(|r| !muted.contains(&r.0));
        total = held_count_unmuted(state, author_hex, &doc_hex, closed.unwrap_or(i64::MAX), &muted)
            .await;
    }
    let needs_key = rows.iter().any(|r| r.6 != 0)
        || archived_reactions.iter().any(|r| r.3 != 0)
        || head_sealed(state, author_hex, doc).await;
    let key = if needs_key { room_key(state, author_hex, doc, viewer_hex).await } else { None };
    let targets: Vec<Vec<u8>> = rows.iter().map(|r| r.4.clone()).collect();
    let mut stacks =
        stack_reactions(state, author_hex, &doc_hex, &targets, archived_reactions, key).await;
    let speakers: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let bylines = crate::profiles::bylines(&state.node_db, &speakers).await.unwrap_or_default();
    let items = rows
        .into_iter()
        .map(
            |(
                speaker,
                leaf,
                seq,
                said_ms,
                hash,
                body,
                sealed,
                edited,
                notice_kind,
                notice_subject,
                made_with,
            )| {
                let words = if sealed != 0 {
                    key.and_then(|k| crate::record::private::open_post_body(&body, &k))
                        .and_then(|b| String::from_utf8(b).ok())
                } else {
                    String::from_utf8(body).ok()
                };
                let byline = bylines.get(&speaker);
                let hash_hex = hex::encode(hash);
                Message {
                    speaker_name: byline.and_then(|b| b.name.clone()),
                    speaker_avatar: byline.and_then(|b| b.avatar.clone()),
                    speaker,
                    leaf,
                    seq: seq as u64,
                    said_ms,
                    words,
                    reactions: stacks.remove(&hash_hex).unwrap_or_default(),
                    hash: hash_hex,
                    edited: edited != 0,
                    notice: notice_kind.and_then(|k| match k as u64 {
                        ChatMessage::NOTICE_MUTED => Some("muted".to_string()),
                        ChatMessage::NOTICE_UNMUTED => Some("unmuted".to_string()),
                        ChatMessage::NOTICE_DEPUTIZED => Some("deputized".to_string()),
                        ChatMessage::NOTICE_UNDEPUTIZED => Some("undeputized".to_string()),
                        _ => None,
                    }),
                    notice_subject,
                    made_with,
                }
            },
        )
        .collect();
    Ok((
        items,
        closed.is_some(),
        more,
        total.min(ringtome_proto::fragment::MAX_ROOM_HISTORY_TOTAL as i64),
    ))
}

/// Messages said in a room since `since_ms` by anyone but `not_speaker`: the chat badge's
/// arithmetic (Curtis, 2026-09-19), one count per room this persona is in.
pub async fn unseen_in(
    state: &AppState,
    author_hex: &str,
    doc_hex: &str,
    since_ms: i64,
    not_speaker: &str,
) -> Result<u64> {
    let rows: Vec<(String, i64)> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, COUNT(*) FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms > ?3 AND speaker_root != ?4 AND deleted = 0
             GROUP BY speaker_root",
            (author_hex, doc_hex, since_ms, not_speaker),
        )
        .await
        .context("counting a room's unseen messages")?;
    if rows.is_empty() {
        return Ok(0);
    }
    // A muted speaker never bolds a room (ruling 8): that is most of what moderation is for.
    let muted = muted_in(state, not_speaker, author_hex, doc_hex).await;
    Ok(rows.iter().filter(|(who, _)| !muted.contains(who)).map(|(_, n)| (*n).max(0) as u64).sum())
}

/// One unseen line, as a desktop alert wants it (attention.rs): who, when, and the words
/// when this node can read them.
pub struct UnseenLine {
    /// The entry's hash, hex: what makes "already announced" answerable.
    pub hash: String,
    pub speaker: String,
    pub speaker_name: Option<String>,
    pub said_ms: i64,
    /// The words as shown (an edit's, when edited), opened with the room's key when sealed;
    /// `None` for a sealed line this reader has no key for, or a moderation notice.
    pub words: Option<String>,
}

/// The lines [`unseen_in`] counts, newest first and at most `limit` of them: the same rows
/// (said since `since_ms`, not by `not_speaker`, not deleted, no muted speaker), opened into
/// words the way [`history`] opens them.
pub async fn unseen_lines(
    state: &AppState,
    author_hex: &str,
    doc_hex: &str,
    since_ms: i64,
    not_speaker: &str,
    limit: i64,
) -> Result<Vec<UnseenLine>> {
    // (speaker, said_ms, entry_hash, body as shown, sealed, notice kind)
    type LineRow = (String, i64, Vec<u8>, Vec<u8>, i64, Option<i64>);
    let rows: Vec<LineRow> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, said_ms, entry_hash, COALESCE(edit_body, body),
                    CASE WHEN edit_body IS NULL THEN sealed ELSE edit_sealed END, notice_kind
             FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms > ?3 AND speaker_root != ?4 AND deleted = 0
             ORDER BY said_ms DESC LIMIT ?5",
            (author_hex, doc_hex, since_ms, not_speaker, limit),
        )
        .await
        .context("reading a room's unseen lines")?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let muted = muted_in(state, not_speaker, author_hex, doc_hex).await;
    let rows: Vec<_> = rows.into_iter().filter(|r| !muted.contains(&r.0)).collect();
    let key = match (
        rows.iter().any(|r| r.4 != 0),
        hex::decode(doc_hex).ok().and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok()),
    ) {
        (true, Some(doc)) => room_key(state, author_hex, &doc, not_speaker).await,
        _ => None,
    };
    let speakers: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let bylines = crate::profiles::bylines(&state.node_db, &speakers).await.unwrap_or_default();
    Ok(rows
        .into_iter()
        .map(|(speaker, said_ms, hash, body, sealed, notice)| {
            let words = if notice.is_some() {
                None
            } else if sealed != 0 {
                key.and_then(|k| crate::record::private::open_post_body(&body, &k))
                    .and_then(|b| String::from_utf8(b).ok())
            } else {
                String::from_utf8(body).ok()
            };
            UnseenLine {
                hash: hex::encode(hash),
                speaker_name: bylines.get(&speaker).and_then(|b| b.name.clone()),
                speaker,
                said_ms,
                words,
            }
        })
        .collect())
}

/// One room's newest live word: a seek on `room_messages_by_room`, read backwards from the
/// newest. Named so the plan test pins it.
const LATEST_IN_ROOM: &str = "SELECT MAX(said_ms) FROM room_messages
     WHERE room_author = ?1 AND room_doc = ?2 AND deleted = 0";

/// When each of these rooms last heard a message: `(room_author, room_doc) -> said_ms`, rooms
/// that have heard nothing absent - what the chats column sorts and bolds by (Curtis,
/// 2026-09-18), and the pulse's bar. One seek per room named: the GROUP BY this replaced read
/// every message the node holds, in every room, to answer for the few asked about (the
/// 2026-10-07 plan audit).
pub async fn latest_for_rooms(
    node_db: &Db,
    rooms: &[(String, String)],
) -> Result<HashMap<(String, String), i64>> {
    let mut out = HashMap::new();
    for (author, doc) in rooms {
        let (latest,): (Option<i64>,) = node_db
            .fetch_one(LATEST_IN_ROOM, (author.as_str(), doc.as_str()))
            .await
            .context("reading a room's latest message")?;
        if let Some(ms) = latest {
            out.insert((author.clone(), doc.clone()), ms);
        }
    }
    Ok(out)
}

/// The chatters (Curtis, 2026-09-18): everyone who has visibly spoken in a room as this
/// node holds it, newest speaker first, each with when they last spoke. Nobody is "in" a
/// room - people are here-and-typing, or unseen - so this is the room's only roster.
pub async fn chatters(node_db: &Db, author_hex: &str, doc_hex: &str) -> Result<Vec<(String, i64)>> {
    let rows: Vec<(String, i64)> = node_db
        .fetch_all(
            "SELECT speaker_root, MAX(said_ms) AS last_ms FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2
             GROUP BY speaker_root ORDER BY last_ms DESC LIMIT ?3",
            (author_hex, doc_hex, ringtome_proto::fragment::MAX_ROOM_PARTICIPANTS as i64),
        )
        .await
        .context("listing a room's chatters")?;
    Ok(rows)
}

/// Who has spoken in a room, as this node holds their chains - the directory answer.
pub async fn participants(node_db: &Db, author_hex: &str, doc_hex: &str) -> Result<Vec<String>> {
    let rows: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT DISTINCT speaker_root FROM room_messages WHERE room_author = ?1 AND room_doc = ?2
             ORDER BY speaker_root LIMIT ?3",
            (author_hex, doc_hex, ringtome_proto::fragment::MAX_ROOM_PARTICIPANTS as i64),
        )
        .await
        .context("listing a room's speakers")?;
    Ok(rows.into_iter().map(|(r,)| r).collect())
}

/// When each line in one room was said, from `from_ms` up to `to_ms`: the room's own lines, never
/// a notice or a deleted one - hrseCommodities' bridles (commodities.rs, 2026-10-06), counted over
/// the public feed's rooms. A range on the room's own index.
pub async fn said_between(
    node_db: &Db,
    room_author: &str,
    room_doc: &str,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<i64>> {
    let rows: Vec<(i64,)> = node_db
        .fetch_all(
            "SELECT said_ms FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms >= ?3 AND said_ms < ?4
               AND deleted = 0 AND notice_kind IS NULL",
            (room_author, room_doc, from_ms, to_ms),
        )
        .await
        .context("reading when a room's lines were said")?;
    Ok(rows.into_iter().map(|(ms,)| ms).collect())
}

/// The bank's three chat reads (`lines_by`, `reactions_by`, `reactions_to`), named so the plan
/// test pins them: each seeks a `_by_speaker` index (node rung 71). Before it, nothing led with
/// `speaker_root`, and every bank catch-up scanned the node's whole room lanes (the 2026-10-07
/// plan audit). The join names `room_author` too, so the reaction side seeks
/// `room_reactions_by_target` rather than building a throwaway index per call.
const LINES_BY: &str =
    "SELECT entry_hash, said_ms FROM room_messages WHERE speaker_root = ?1 AND notice_kind IS NULL";
const REACTIONS_BY: &str = "SELECT entry_hash, said_ms FROM room_reactions WHERE speaker_root = ?1";
const REACTIONS_TO: &str = "SELECT r.entry_hash, r.said_ms, r.speaker_root FROM room_reactions r
     JOIN room_messages m ON m.entry_hash = r.target_hash
         AND m.room_author = r.room_author AND m.room_doc = r.room_doc
     WHERE m.speaker_root = ?1 AND r.speaker_root <> ?1";

/// What a persona has said and been answered with in rooms, for their HorseBucks (bank.rs,
/// 2026-09-29): their own lines (never a moderation notice) as `(entry hash hex, said_ms)`.
pub async fn lines_by(node_db: &Db, root_hex: &str) -> Result<Vec<(String, i64)>> {
    let rows: Vec<(Vec<u8>, i64)> =
        node_db.fetch_all(LINES_BY, (root_hex,)).await.context("listing a persona's chat lines")?;
    Ok(rows.into_iter().map(|(h, ms)| (hex::encode(h), ms)).collect())
}

/// The reactions a persona gave, as `(entry hash hex, said_ms)`, taken-back ones included: the
/// saying earned it.
pub async fn reactions_by(node_db: &Db, root_hex: &str) -> Result<Vec<(String, i64)>> {
    let rows: Vec<(Vec<u8>, i64)> = node_db
        .fetch_all(REACTIONS_BY, (root_hex,))
        .await
        .context("listing a persona's chat reactions")?;
    Ok(rows.into_iter().map(|(h, ms)| (hex::encode(h), ms)).collect())
}

/// The reactions others gave to a persona's own lines, as `(reaction entry hash hex, said_ms,
/// the reactor's root)`.
pub async fn reactions_to(node_db: &Db, root_hex: &str) -> Result<Vec<(String, i64, String)>> {
    let rows: Vec<(Vec<u8>, i64, String)> = node_db
        .fetch_all(REACTIONS_TO, (root_hex,))
        .await
        .context("listing reactions to a persona's lines")?;
    Ok(rows.into_iter().map(|(h, ms, who)| (hex::encode(h), ms, who)).collect())
}

/// The fragment lane's directory answer (CHAT.md, ruling 4): who has spoken here, to a
/// dialer the room admits - anyone for an open room; for a sealed one, a dialer serving
/// `for_root` with `for_root` admitted by the seal. "Nobody" and "not for you" alike.
pub async fn answer_room(
    state: &AppState,
    conn: &iroh::endpoint::Connection,
    author: &[u8; 32],
    doc: &[u8; 16],
    for_root: &[u8; 32],
    key_proof: Option<[u8; 32]>,
) -> ringtome_proto::fragment::FragmentMessage {
    let empty = ringtome_proto::fragment::FragmentMessage::Room { participants: Vec::new() };
    let author_hex = hex::encode(author);
    let doc_hex = hex::encode(doc);
    let Some((head, _)) = room_head(state, &author_hex, doc).await else { return empty };
    if head.format != Some(ringtome_proto::registry::doc_format::ROOM) {
        return empty;
    }
    if !fragment_door_admits(state, conn, &head, &author_hex, doc, for_root, key_proof).await {
        return empty;
    }
    // The most recent speakers, newest first - this node's own lines, then whatever directory it
    // was told (2026-09-29): enough for a newcomer to find the room with its creator's node dark.
    let roots = recent_speakers(&state.node_db, &author_hex, &doc_hex).await;
    let participants = roots.iter().filter_map(|r| crate::pubkey::decode(r)).collect();
    ringtome_proto::fragment::FragmentMessage::Room { participants }
}

/// The directory with where to reach each speaker (2026-09-29), under the same door as
/// `answer_room`: the endpoints this node already knows serve them, asking nobody while it
/// answers - a newcomer holds no speaker's key tree, and a root alone finds no node.
pub async fn answer_room_reach(
    state: &AppState,
    conn: &iroh::endpoint::Connection,
    author: &[u8; 32],
    doc: &[u8; 16],
    for_root: &[u8; 32],
    key_proof: Option<[u8; 32]>,
) -> ringtome_proto::fragment::FragmentMessage {
    use ringtome_proto::fragment::{FragmentMessage, MAX_REACH_ENDPOINTS, MAX_ROOM_REACH};
    let empty = FragmentMessage::RoomReach { speakers: Vec::new() };
    let author_hex = hex::encode(author);
    let doc_hex = hex::encode(doc);
    let Some((head, _)) = room_head(state, &author_hex, doc).await else { return empty };
    if head.format != Some(ringtome_proto::registry::doc_format::ROOM) {
        return empty;
    }
    if !fragment_door_admits(state, conn, &head, &author_hex, doc, for_root, key_proof).await {
        return empty;
    }
    let ours = state.endpoint.id().to_string();
    let mut speakers = Vec::new();
    for root_hex in recent_speakers(&state.node_db, &author_hex, &doc_hex)
        .await
        .into_iter()
        .take(MAX_ROOM_REACH)
    {
        let Some(root) = crate::pubkey::decode(&root_hex) else { continue };
        // This node serves them too when they're hosted here.
        let mut eps: Vec<String> =
            if crate::identity::is_hosted(&state.node_db, &root_hex).await.unwrap_or(false) {
                vec![ours.clone()]
            } else {
                Vec::new()
            };
        for ep in known_endpoints(state, &root_hex).await {
            if !eps.contains(&ep) {
                eps.push(ep);
            }
        }
        let endpoints = eps
            .iter()
            .filter_map(|e| e.parse::<iroh::PublicKey>().ok())
            .map(|k| *k.as_bytes())
            .take(MAX_REACH_ENDPOINTS)
            .collect();
        speakers.push((root, endpoints));
    }
    FragmentMessage::RoomReach { speakers }
}

// ---------------------------------------------------------------------------------------------
// The memo, folded from the chains

/// Fold one persona's CHAT chains into the memo (the fold lane's hook, on a CHAT move):
/// every message on every room chain this node holds of theirs, keyed by the chain and
/// its seq so a re-fold costs nothing new. Then the room budget (ruling 6).
/// user-db open 2 of 5 (tests/conventions.rs): one persona per CHAT-move edge.
pub async fn refresh_from(state: &AppState, root: &str, _force: bool) {
    if let Err(e) = refresh_inner(state, root).await {
        tracing::debug!(root = %root, error = ?e, "room memo refresh failed");
    }
}

async fn refresh_inner(state: &AppState, root: &str) -> Result<()> {
    let Some(db) = state.user_dbs.get(root).await? else { return Ok(()) };
    let entries = crate::record::imaol::chat_entries(&db).await.map_err(|e| anyhow!("{e}"))?;
    let now = crate::clock::now_ms();
    let mut rooms: std::collections::BTreeSet<(String, String)> = Default::default();
    let hosted = crate::identity::is_hosted(&state.node_db, root).await.unwrap_or(false);
    let mut covers: Vec<(String, String, Vec<[u8; 16]>)> = Vec::new();
    let mut landed = 0u64;
    // A group's rooms keep what its members say (plans/GROUP_ROOMS.md): a line from anyone the
    // group doesn't count now is the room's only when it was said before they went - removed, or
    // left - as their posts from before stay; a stranger's never is. Asked once a room per fold:
    // the group, and until when this speaker's lines count (`i64::MAX` for a member).
    type Door = Option<(ringtome_proto::roster::GroupId, i64)>;
    let mut doors: HashMap<(String, String), Door> = HashMap::new();
    let mut group_pictures: std::collections::BTreeSet<ringtome_proto::roster::GroupId> =
        Default::default();
    for signed in &entries {
        let entry = signed.entry();
        let Some(instance) = entry.chain.instance else { continue };
        let Payload::Inline(payload) = &entry.payload else { continue };
        let Ok(msg) = ChatMessage::decode(payload) else { continue };
        let room_author = hex::encode(msg.room_author);
        let room_doc = hex::encode(instance);
        let door = match doors.get(&(room_author.clone(), room_doc.clone())) {
            Some(d) => *d,
            None => {
                let d = match crate::roster::room_of(state, &room_author, &room_doc).await {
                    Some(room) => {
                        let until = if crate::roster::is_member(state, &room.group, root).await {
                            i64::MAX
                        } else {
                            crate::roster::out_since(state, &room.group, root)
                                .await
                                .unwrap_or(i64::MIN)
                        };
                        Some((room.group, until))
                    }
                    None => None,
                };
                doors.insert((room_author.clone(), room_doc.clone()), d);
                d
            }
        };
        if let Some((group, until)) = door {
            if entry.timestamp_ms >= until {
                continue;
            }
            // Its pictures ride the speaker's lane for the group, and come with the group.
            if !msg.refs.is_empty() && !hosted {
                group_pictures.insert(group);
            }
        }
        rooms.insert((room_author.clone(), room_doc.clone()));
        if let Some(earlier) = msg.retracts {
            // Taken back (slices 8 and 9): the earlier entry of this speaker's stops
            // counting - a reaction withdrawn, or a line deleted. Chain order puts the
            // original before its retraction, and a re-fold ignores the original's insert,
            // so the mark sticks.
            state
                .node_db
                .execute(
                    "UPDATE room_reactions SET withdrawn = 1 WHERE speaker_root = ?1 AND entry_hash = ?2",
                    (root, earlier.to_vec()),
                )
                .await
                .context("withdrawing a reaction")?;
            state
                .node_db
                .execute(
                    "UPDATE room_messages SET deleted = 1 WHERE speaker_root = ?1 AND entry_hash = ?2",
                    (root, earlier.to_vec()),
                )
                .await
                .context("deleting a line")?;
            continue;
        }
        if let Some(earlier) = msg.edits {
            // Edited (slice 8): the newest edit's words stand in the old line's place.
            state
                .node_db
                .execute(
                    "UPDATE room_messages SET edit_hash = ?3, edit_body = ?4, edit_sealed = ?5, edited_ms = ?6
                     WHERE speaker_root = ?1 AND entry_hash = ?2 AND (edited_ms IS NULL OR edited_ms < ?6)",
                    (root, earlier.to_vec(), signed.hash().to_vec(), msg.body.clone(), i64::from(msg.sealed), entry.timestamp_ms),
                )
                .await
                .context("editing a line")?;
            // What it was made with sticks (made_with.rs): an edit made with a key marks the line
            // whichever edit is newest, and an edit by hand never unmarks it.
            if let Some(made_with) = &msg.made_with {
                state
                    .node_db
                    .execute(
                        "UPDATE room_messages SET made_with = COALESCE(made_with, ?3)
                         WHERE speaker_root = ?1 AND entry_hash = ?2",
                        (root, earlier.to_vec(), made_with.as_str()),
                    )
                    .await
                    .context("marking an edited line")?;
            }
            continue;
        }
        if let Some(target) = msg.reacts_to {
            // A reaction (slice 9) files under its target, never among the lines.
            state
                .node_db
                .execute(
                    "INSERT OR IGNORE INTO room_reactions
                       (room_author, room_doc, target_hash, speaker_root, speaker_leaf, seq, said_ms, entry_hash, body, sealed, noted_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    (
                        room_author.as_str(),
                        room_doc.as_str(),
                        target.to_vec(),
                        root,
                        hex::encode(entry.chain.author),
                        entry.seq as i64,
                        entry.timestamp_ms,
                        signed.hash().to_vec(),
                        msg.body.clone(),
                        i64::from(msg.sealed),
                        now,
                    ),
                )
                .await
                .context("noting a room reaction")?;
            // A sticker's picture travels as a line's does (2026-09-28).
            if !msg.refs.is_empty() && !hosted && door.is_none() {
                covers.push((room_author.clone(), hex::encode(signed.hash()), msg.refs.clone()));
            }
            continue;
        }
        landed += state
            .node_db
            .execute(
                "INSERT OR IGNORE INTO room_messages
                   (room_author, room_doc, speaker_root, speaker_leaf, seq, said_ms, entry_hash, body, sealed, noted_ms,
                    notice_kind, notice_subject, made_with)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                (
                    room_author.as_str(),
                    room_doc.as_str(),
                    root,
                    hex::encode(entry.chain.author),
                    entry.seq as i64,
                    entry.timestamp_ms,
                    signed.hash().to_vec(),
                    msg.body.clone(),
                    i64::from(msg.sealed),
                    now,
                    msg.notice.map(|(kind, _)| kind as i64),
                    msg.notice.map(|(_, who)| hex::encode(who)),
                    msg.made_with.clone(),
                ),
            )
            .await
            .context("noting a room message")?;
        if !msg.refs.is_empty() && !hosted && door.is_none() {
            covers.push((room_author.clone(), hex::encode(signed.hash()), msg.refs.clone()));
        }
    }
    for group in group_pictures {
        crate::roster::catch_up_soon(state, group);
    }
    let mut pruned = false;
    for (room_author, room_doc) in rooms {
        pruned |= enforce_budget(state, &db, &room_author, &room_doc).await?;
    }
    // New words landed in the memo, which lives beside every reader's own data rather than
    // in it: nudge every hosted persona's live stream, so the chat badge moves the moment a
    // room does (Curtis, 2026-09-19) rather than at their next own write.
    if landed > 0 {
        if let Ok(readers) = crate::identity::hosted_roots(&state.node_db).await {
            for reader in readers {
                state.view_epochs.bump(&reader);
            }
        }
    }
    // The media the messages embed (ruling 11), off the fold's path: the cover walk dials
    // when a twin is missing, and a fold must not wait on the network. Only what the prune
    // left standing is wanted.
    if !covers.is_empty() {
        let state = state.clone();
        let speaker = root.to_string();
        tokio::spawn(async move {
            for (room_author, hash_hex, refs) in covers {
                let still: Option<(i64,)> = state
                    .node_db
                    .fetch_optional(
                        "SELECT 1 FROM room_messages WHERE speaker_root = ?1 AND entry_hash = ?2",
                        (speaker.as_str(), hex::decode(&hash_hex).unwrap_or_default()),
                    )
                    .await
                    .unwrap_or(None);
                if still.is_none() {
                    continue;
                }
                cover_message(&state, &room_author, &speaker, &hash_hex, &refs).await;
            }
        });
    }
    // A prune moved a chain's FLOOR, which the frontier memo never raises on its own (it
    // heals on the sweep's beat): reconcile now, so the next Hello claims the true floor
    // and the archive can plan a backfill beneath it (ruling 6 - the full-sync pull).
    if pruned {
        if let Err(e) = crate::net::frontier::reconcile_from_entries(state, root).await {
            tracing::debug!(root = %root, error = ?e, "floor reconcile after a room prune failed");
        }
    }
    Ok(())
}

/// The room budget (CHAT.md, ruling 6): keep the newest `ROOM_BUDGET` messages of a room,
/// prune each speaker's chain held HERE beneath the cut, and the memo rows with them.
/// Answers whether anything was pruned.
async fn enforce_budget(
    state: &AppState,
    db: &Db,
    room_author: &str,
    room_doc: &str,
) -> Result<bool> {
    // The archivist keeps the room whole (ruling 6): the creator's node, or a node whose
    // operator pressed full-sync.
    if archivist_here(state, room_author, room_doc).await {
        return Ok(false);
    }
    let budget = room_budget() as i64;
    let cut: Option<(i64,)> = state
        .node_db
        .fetch_optional(
            "SELECT said_ms FROM room_messages WHERE room_author = ?1 AND room_doc = ?2
             ORDER BY said_ms DESC, seq DESC LIMIT 1 OFFSET ?3",
            (room_author, room_doc, budget),
        )
        .await
        .context("finding a room's budget cut")?;
    let Some((cut_ms,)) = cut else { return Ok(false) };
    // Every chain with rows at or beneath the cut: its floor is its first row above it.
    let chains: Vec<(String, i64)> = state
        .node_db
        .fetch_all(
            "SELECT speaker_leaf, MIN(seq) FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms > ?3 GROUP BY speaker_leaf",
            (room_author, room_doc, cut_ms),
        )
        .await
        .context("finding the chains' floors")?;
    let Ok(instance) = hex::decode(room_doc).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
        return Ok(false);
    };
    let Ok(instance) = instance else { return Ok(false) };
    // The pruned lines' media goes with them (ruling 11): their covers released, the twins
    // nothing covers forgotten.
    let dropped: Vec<(String, Vec<u8>)> = state
        .node_db
        .fetch_all(
            "SELECT speaker_root, entry_hash FROM room_messages
             WHERE room_author = ?1 AND room_doc = ?2 AND said_ms <= ?3",
            (room_author, room_doc, cut_ms),
        )
        .await
        .context("listing the lines a room's budget drops")?;
    let mut by_speaker: HashMap<String, Vec<String>> = HashMap::new();
    for (speaker, hash) in dropped {
        by_speaker.entry(speaker).or_default().push(hex::encode(hash));
    }
    for (speaker, hashes) in by_speaker {
        crate::fragments::release_covers(&state.node_db, &speaker, &hashes).await?;
    }
    for (leaf, floor) in chains {
        crate::record::imaol::prune_chain_below(
            db,
            &leaf,
            service::CHAT,
            Some(instance),
            floor as u64,
        )
        .await
        .map_err(|e| anyhow!("{e}"))?;
    }
    state
        .node_db
        .execute(
            "DELETE FROM room_messages WHERE room_author = ?1 AND room_doc = ?2 AND said_ms <= ?3",
            (room_author, room_doc, cut_ms),
        )
        .await
        .context("pruning a room's memo beneath its budget")?;
    state
        .node_db
        .execute(
            "DELETE FROM room_reactions WHERE room_author = ?1 AND room_doc = ?2 AND said_ms <= ?3",
            (room_author, room_doc, cut_ms),
        )
        .await
        .context("pruning a room's reactions beneath its budget")?;
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Reaching the room: the creator's node is the directory of record

/// The nodes that serve one speaker, as this node knows them: their own key tree's endpoints.
/// Every participant mirrors every other's room chain (CHAT.md, ruling 4), so any speaker's node
/// is a place to fetch any chain from - and to push one to - when the creator's node is dark.
async fn speaker_endpoints(state: &AppState, speaker: &str) -> Vec<String> {
    let mut out = known_endpoints(state, speaker).await;
    // A speaker whose tree this node holds but whose peer rows it never derived: their signed
    // serving records, resolved (the key lane's rung for an author it has never dialled).
    if out.is_empty() {
        crate::net::sync::derive_peers_for(state, speaker).await;
        out = known_endpoints(state, speaker).await;
    }
    out
}

/// Where this node already knows a speaker is served, asking nobody: their key tree's
/// endpoints, their peer rows, and what a room directory said about them (2026-09-29: a newcomer
/// holds none of a speaker's tree, and can't find their node from their root alone).
async fn known_endpoints(state: &AppState, speaker: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for leaf in crate::idface::stored_tree_leaves(state, speaker).await {
        let ep = crate::idface::leaf_via_to_endpoint(state, speaker, &leaf).await;
        if ep != leaf && !out.contains(&ep) {
            out.push(ep);
        }
    }
    for ep in crate::net::sync::peers_for(&state.node_db, speaker).await.unwrap_or_default() {
        if !out.contains(&ep) {
            out.push(ep);
        }
    }
    let told: Vec<(String,)> = state
        .node_db
        .fetch_all(
            "SELECT endpoints FROM room_directory WHERE speaker_root = ?1 AND endpoints != '' ORDER BY heard_ms DESC LIMIT 4",
            (speaker,),
        )
        .await
        .unwrap_or_default();
    for (list,) in told {
        for ep in list.split(',').filter(|e| !e.is_empty()) {
            if !out.iter().any(|o| o == ep) {
                out.push(ep.to_string());
            }
        }
    }
    out
}

/// How many speakers a room's directory names: the most recent (Curtis, 2026-09-29: "just
/// keeping track of the last 20-50 people to post in a room should be loads for anybody to get
/// bootstrapped, even in pretty adverse network conditions").
const ROOM_DIRECTORY: usize = 50;
/// How long a remembered directory stands before the pulse asks for it again.
const DIRECTORY_STALE_MS: i64 = 60 * 60 * 1000;

/// The room's most recent speakers as this node knows them, newest first, at most
/// `ROOM_DIRECTORY`: who spoke in the lines it holds, then whoever a directory answer named. What
/// this node tells a dialer who asks, and whom it asks itself when the creator's node is dark.
async fn recent_speakers(node_db: &Db, author_hex: &str, doc_hex: &str) -> Vec<String> {
    let heard: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT speaker_root FROM room_messages WHERE room_author = ?1 AND room_doc = ?2
             GROUP BY speaker_root ORDER BY MAX(said_ms) DESC LIMIT ?3",
            (author_hex, doc_hex, ROOM_DIRECTORY as i64),
        )
        .await
        .unwrap_or_default();
    let told: Vec<(String,)> = node_db
        .fetch_all(
            "SELECT speaker_root FROM room_directory WHERE room_author = ?1 AND room_doc = ?2
             ORDER BY heard_ms DESC LIMIT ?3",
            (author_hex, doc_hex, ROOM_DIRECTORY as i64),
        )
        .await
        .unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for (r,) in heard.into_iter().chain(told) {
        if out.len() >= ROOM_DIRECTORY {
            break;
        }
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

/// Keep a directory answer: its speakers, in its order, with where each is served when the
/// answer said - the fifty most recently heard kept. An answer that names no endpoints (an older
/// node's) leaves any already known in place.
async fn remember_directory(
    node_db: &Db,
    author_hex: &str,
    doc_hex: &str,
    speakers: &[(String, Vec<String>)],
) {
    let now = crate::clock::now_ms();
    for (i, (speaker, endpoints)) in speakers.iter().take(ROOM_DIRECTORY).enumerate() {
        let _ = node_db
            .execute(
                "INSERT INTO room_directory (room_author, room_doc, speaker_root, heard_ms, endpoints) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (room_author, room_doc, speaker_root) DO UPDATE SET heard_ms = MAX(heard_ms, excluded.heard_ms),
                   endpoints = CASE WHEN excluded.endpoints = '' THEN endpoints ELSE excluded.endpoints END",
                (author_hex, doc_hex, speaker.as_str(), now - i as i64, endpoints.join(",")),
            )
            .await;
    }
    let _ = node_db
        .execute(
            "DELETE FROM room_directory WHERE room_author = ?1 AND room_doc = ?2 AND speaker_root NOT IN
               (SELECT speaker_root FROM room_directory WHERE room_author = ?1 AND room_doc = ?2
                ORDER BY heard_ms DESC LIMIT ?3)",
            (author_hex, doc_hex, ROOM_DIRECTORY as i64),
        )
        .await;
}

/// When this node last learned the room's directory from somebody, if ever.
async fn directory_learned_ms(node_db: &Db, author_hex: &str, doc_hex: &str) -> Option<i64> {
    node_db
        .fetch_optional::<(Option<i64>,)>(
            "SELECT MAX(heard_ms) FROM room_directory WHERE room_author = ?1 AND room_doc = ?2",
            (author_hex, doc_hex),
        )
        .await
        .ok()
        .flatten()
        .and_then(|(ms,)| ms)
}

/// Ask for the room's directory - the creator's node first (the directory of record), then any
/// node this one knows holds the room: the recent speakers' own, whoever passed the room to
/// `viewer_hex`, and the nodes that delivered the room post itself (CHAT.md, ruling 4; Curtis,
/// 2026-09-29: a newcomer with the creator's node dark has nobody to ask otherwise). The
/// creator's answer stands even when it names nobody - a room nobody has spoken in yet; anyone
/// else's counts only when it names somebody. Remembered, and returned with whether the
/// creator's node answered at all (a dark creator isn't dialed again for every chain).
async fn directory_ask(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
) -> (Vec<String>, bool) {
    let (Some(author), Some(for_root)) =
        (crate::pubkey::decode(author_hex), crate::pubkey::decode(viewer_hex))
    else {
        return (Vec::new(), false);
    };
    let doc_hex = hex::encode(doc);
    let creator = creator_endpoints(state, author_hex).await;
    let mut others: Vec<String> = Vec::new();
    let add = |eps: Vec<String>, out: &mut Vec<String>| {
        for ep in eps {
            if !creator.contains(&ep) && !out.contains(&ep) {
                out.push(ep);
            }
        }
    };
    for speaker in recent_speakers(&state.node_db, author_hex, &doc_hex).await {
        if speaker != viewer_hex && speaker != author_hex {
            add(speaker_endpoints(state, &speaker).await, &mut others);
        }
    }
    if let Some(via) =
        crate::fanout::introducer(&state.node_db, viewer_hex, author_hex, &doc_hex).await
    {
        add(speaker_endpoints(state, &via).await, &mut others);
    }
    add(
        crate::fragments::deliverers_of(&state.node_db, author_hex).await.unwrap_or_default(),
        &mut others,
    );
    let ours = state.endpoint.id().to_string();
    let asks: Vec<(String, bool)> = creator
        .iter()
        .map(|e| (e.clone(), true))
        .chain(others.iter().map(|e| (e.clone(), false)))
        .filter(|(e, _)| *e != ours)
        .collect();
    // Raced, staggered (net::race, 2026-10-30), the creator's endpoints first: each ask is one
    // round trip. A creator slower than the head start and somebody else's answer counts as not
    // answering this time, and the pull goes to the others - each of whom holds the whole room.
    let room = *doc;
    let won = crate::net::race::first(asks, crate::net::race::STAGGER, |(endpoint, from_creator)| {
        let state = state.clone();
        async move {
            let (state, doc) = (&state, &room);
            // Where each speaker is served, if the node knows the question; the bare directory
            // from a node that predates it.
            let answer: anyhow::Result<Vec<(String, Vec<String>)>> =
                match crate::net::fragment::fetch_room_reach(state, &endpoint, &author, doc, &for_root)
                    .await
                {
                    Ok(rows) => Ok(rows
                        .into_iter()
                        .map(|(root, eps)| {
                            let eps = eps
                                .iter()
                                .filter_map(|e| iroh::PublicKey::from_bytes(e).ok())
                                .map(|k| k.to_string())
                                .collect();
                            (hex::encode(root), eps)
                        })
                        .collect()),
                    Err(_) => crate::net::fragment::fetch_room(state, &endpoint, &author, doc, &for_root)
                        .await
                        .map(|list| list.iter().map(|r| (hex::encode(r), Vec::new())).collect()),
                };
            match answer {
                Ok(rows) if from_creator || !rows.is_empty() => Some(rows),
                Ok(_) => None,
                Err(e) => {
                    tracing::debug!(endpoint = %endpoint, error = ?e, "room directory ask failed");
                    None
                }
            }
        }
    })
    .await;
    match won {
        Some(((_, from_creator), rows)) => {
            remember_directory(&state.node_db, author_hex, &doc_hex, &rows).await;
            (rows.into_iter().map(|(r, _)| r).collect(), from_creator)
        }
        None => (Vec::new(), false),
    }
}

/// The endpoints that serve the room's creator, in the order the key lane asks them.
async fn creator_endpoints(state: &AppState, author_hex: &str) -> Vec<String> {
    let mut endpoints: Vec<String> = Vec::new();
    if let Ok(Some((_, Some(via)))) = crate::idface::foreign_fetch_row(state, author_hex).await {
        endpoints.push(via);
    }
    for leaf in crate::idface::stored_tree_leaves(state, author_hex).await {
        let ep = crate::idface::leaf_via_to_endpoint(state, author_hex, &leaf).await;
        if ep != leaf && !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    for ep in crate::net::sync::peers_for(&state.node_db, author_hex).await.unwrap_or_default() {
        if !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    endpoints
}

/// The creator's computers that are provably theirs: the ones their key tree names, and the peer
/// rows a leaf of theirs stands behind. `creator_endpoints` without its first guess, for the one
/// caller that must know the difference (`push_room`).
async fn creator_own_endpoints(state: &AppState, author_hex: &str) -> Vec<String> {
    let mut endpoints: Vec<String> = Vec::new();
    for leaf in crate::idface::stored_tree_leaves(state, author_hex).await {
        let ep = crate::idface::leaf_via_to_endpoint(state, author_hex, &leaf).await;
        if ep != leaf && !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    for (ep, leaf, _) in
        crate::net::sync::peer_leaves(&state.node_db, author_hex).await.unwrap_or_default()
    {
        if leaf.is_some() && !endpoints.contains(&ep) {
            endpoints.push(ep);
        }
    }
    endpoints
}

/// The viewer's own other computers, proven so (Curtis, 2026-10-30: a chat held on one computer,
/// opened on another while the other person's node was off - and the second showed only its own
/// half). A sibling that was there when the room spoke holds every speaker's chain, though it is
/// nobody the room names: not the creator, not a speaker, not another participant.
async fn sibling_endpoints(state: &AppState, root_hex: &str) -> Vec<String> {
    let ours = state.endpoint.id().to_string();
    crate::net::sync::peer_leaves(&state.node_db, root_hex)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|(ep, leaf, _)| leaf.is_some() && *ep != ours)
        .map(|(ep, _, _)| ep)
        .collect()
}

/// Push this persona's room chain to the creator's node (a participant's half of ruling
/// 4): one room-scoped exchange, at the first creator endpoint that answers. Nothing to
/// push when the creator is hosted here - the chain is already where the directory reads.
/// When the creator's own computer didn't take it - dark, or the one that answered only holds
/// the room - every other speaker's node is told instead.
pub async fn push_room(state: &AppState, root_hex: &str, author_hex: &str, doc: &[u8; 16]) {
    if crate::identity::is_hosted(&state.node_db, author_hex).await.unwrap_or(false) {
        return; // this node IS the directory: the others pull from it
    }
    // Each list raced, staggered (net::race): a dark computer costs the next a head start.
    let creator = creator_endpoints(state, author_hex).await;
    match crate::net::sync::sync_room_with_first(state, root_hex, &creator, *doc).await {
        // Told, when the one that took it is the creator's own computer. `creator_endpoints`
        // begins with wherever this node first read the creator from, which need not be theirs
        // (Curtis, 2026-11-22: lines said in a room whose creator's phone was off "never reached"
        // another speaker, then or later). A node that merely holds the room takes the push as
        // readily, and nobody asks it who has spoken - so with only its word, the speakers are
        // told as well, as they are when nobody answered.
        Ok((took, stats)) => {
            let theirs = creator_own_endpoints(state, author_hex).await.contains(&took);
            tracing::debug!(root = %root_hex, room = %hex::encode(doc), sent = stats.sent, %took, theirs, "room chain pushed toward the creator's node");
            if theirs {
                return;
            }
        }
        Err(e) => {
            tracing::debug!(root = %root_hex, error = ?e, "room push failed")
        }
    }
    // The creator's node is dark: every other speaker's node instead (ruling 4), each of whom
    // mirrors every chain in the room (Curtis, 2026-09-29: the room goes on while its creator's
    // computer is off) - and a group room's every member's node first, which holds it whole.
    let doc_hex = hex::encode(doc);
    if let Some(group) = room_group(state, author_hex, doc).await {
        let members = crate::roster::group_endpoints(state, &group).await;
        if crate::net::sync::sync_room_with_first(state, root_hex, &members, *doc).await.is_ok() {
            return;
        }
    }
    let mut lists: Vec<Vec<String>> = Vec::new();
    for speaker in recent_speakers(&state.node_db, author_hex, &doc_hex).await {
        if speaker == root_hex
            || speaker == author_hex
            || crate::identity::is_hosted(&state.node_db, &speaker).await.unwrap_or(false)
        {
            continue;
        }
        lists.push(speaker_endpoints(state, &speaker).await);
    }
    // Every speaker's node told, a few at once (net::race::each, 2026-10-31): a dark one used to
    // hold up the rest behind it.
    let (root, room) = (root_hex.to_string(), *doc);
    crate::net::race::each(lists, crate::net::race::AT_ONCE, |theirs| {
        let (state, root, theirs) = (state.clone(), root.clone(), theirs.clone());
        async move { crate::net::sync::sync_room_with_first(&state, &root, &theirs, room).await.is_ok() }
    })
    .await;
}

/// Pull a room: ask the creator's node who has spoken, then pull each speaker's chain for
/// this room from it (the reader's half of ruling 4), and fold what landed. Returns how
/// many speakers' chains were exchanged.
pub async fn sync_room(
    state: &AppState,
    root_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
) -> Result<usize> {
    let doc_hex = hex::encode(doc);
    let creator_here =
        crate::identity::is_hosted(&state.node_db, author_hex).await.unwrap_or(false);
    crate::pubkey::decode(root_hex).ok_or_else(|| anyhow!("bad root"))?;
    crate::pubkey::decode(author_hex).ok_or_else(|| anyhow!("bad room author"))?;
    let endpoints =
        if creator_here { Vec::new() } else { creator_endpoints(state, author_hex).await };
    let mut creator_dark = false;
    // A sealed room's door now answers to the key (Curtis, 2026-09-20), so fetch it before
    // asking - otherwise the first pull of a room somebody passed along has nothing to show
    // and waits for a read to prime it.
    if !creator_here {
        if let Some((head, _)) = room_head(state, author_hex, doc).await {
            if head.trusted_only {
                room_key(state, author_hex, doc, root_hex).await;
            }
        }
    }
    // The directory: local when the creator is hosted here, else the first creator endpoint
    // that answers.
    let mut speakers: Vec<String> = if creator_here {
        let mut who = participants(&state.node_db, author_hex, &doc_hex).await?;
        // The people the SEAL admits are speakers too, before they have ever been heard
        // from (Curtis, 2026-09-20, from a chat whose first word did not arrive): the
        // creator's node is the directory of record, and a directory listing only those
        // who already reached it cannot bootstrap the first message of a room sealed to
        // named people. It waits on the speaker's own push landing - and a push tries the
        // first endpoint that answers, once, with nothing behind it if that endpoint was
        // the wrong one. Knowing who may speak is enough to go and ask them.
        for m in
            crate::postkeys::members(&state.node_db, author_hex, &doc_hex).await.unwrap_or_default()
        {
            if !who.contains(&m) {
                who.push(m);
            }
        }
        who
    } else {
        // The creator's node first; with it dark, anyone this node knows holds the room (Curtis,
        // 2026-09-29: can the others go on talking? And can a newcomer find them?). A dark
        // creator isn't dialed again for every chain below - each dial is a timeout.
        let (found, creator_answered) = directory_ask(state, root_hex, author_hex, doc).await;
        creator_dark = !creator_answered;
        found
    };
    // Every recent speaker this node knows of, too (ruling 4): its own lines' and any directory
    // it was told, so a speaker already known is still one to pull.
    for known in recent_speakers(&state.node_db, author_hex, &doc_hex).await {
        if !speakers.contains(&known) {
            speakers.push(known);
        }
    }
    // A group's room: everyone in the group may have spoken, and every member's node holds the
    // room (plans/GROUP_ROOMS.md) - the roster is the directory, before anyone is heard from.
    let group = room_group(state, author_hex, doc).await;
    let group_eps = match &group {
        Some(g) => {
            for m in crate::roster::members_of(state, g).await {
                if !speakers.contains(&m) {
                    speakers.push(m);
                }
            }
            crate::roster::group_endpoints(state, g).await
        }
        None => Vec::new(),
    };
    if !speakers.contains(&author_hex.to_string()) {
        speakers.push(author_hex.to_string());
    }
    let others: Vec<String> = speakers.iter().filter(|s| *s != root_hex).cloned().collect();
    speakers.retain(|s| s != root_hex);
    let siblings = sibling_endpoints(state, root_hex).await;
    // Each speaker's candidates first - this node's own knowledge, asking nobody.
    let mut plans: Vec<(String, Vec<String>, Vec<String>)> = Vec::new();
    for speaker in speakers {
        if crate::identity::is_hosted(&state.node_db, &speaker).await.unwrap_or(false) {
            continue; // their chain is already here, whole
        }
        // The creator's node holds every speaker's chain (ruling 6); the speaker's own nodes
        // are the fallback, then every other participant's (ruling 4: each mirrors the rest).
        let mut candidates = if creator_dark { Vec::new() } else { endpoints.clone() };
        for ep in speaker_endpoints(state, &speaker).await {
            if !candidates.contains(&ep) {
                candidates.push(ep);
            }
        }
        for other in others.iter().filter(|o| **o != speaker && **o != author_hex) {
            for ep in speaker_endpoints(state, other).await {
                if !candidates.contains(&ep) {
                    candidates.push(ep);
                }
            }
        }
        for ep in &group_eps {
            if !candidates.contains(ep) {
                candidates.push(ep.clone());
            }
        }
        let theirs: Vec<String> =
            siblings.iter().filter(|ep| !candidates.contains(ep)).cloned().collect();
        plans.push((speaker, candidates, theirs));
    }
    // Then the speakers' chains, a few at once (net::race::each, 2026-10-31): each is its own
    // chain from its own candidates, and a dark creator used to hold up every speaker after the
    // first one it stalled.
    let room = *doc;
    let pulled = crate::net::race::each(
        plans,
        crate::net::race::AT_ONCE,
        |(speaker, candidates, theirs)| {
            let (state, speaker, candidates, theirs) =
                (state.clone(), speaker.clone(), candidates.clone(), theirs.clone());
            async move { pull_speaker_chain(&state, &speaker, &candidates, &theirs, room).await }
        },
    )
    .await;
    let exchanged: usize = pulled.iter().map(|(_, (n, _))| n).sum();
    let landed = pulled.iter().any(|(_, (_, l))| *l);
    // What the durable lane brought is news to the sockets too.
    if landed {
        if let Some(live) = state.live.get(doc) {
            let _ = live.events.send(LiveEvent::Message);
        }
    }
    state
        .node_db
        .execute(
            "UPDATE rooms_open SET synced_ms = ?1 WHERE root_pubkey = ?2 AND room_author = ?3 AND room_doc = ?4",
            (crate::clock::now_ms(), root_hex, author_hex, doc_hex.as_str()),
        )
        .await
        .context("stamping a room sync")?;
    Ok(exchanged)
}

/// One speaker's chain for a room, as `sync_room` pulls it: the viewer's own computers first,
/// then the room's own nodes. How many exchanges went through, and whether anything landed.
async fn pull_speaker_chain(
    state: &AppState,
    speaker: &str,
    candidates: &[String],
    theirs: &[String],
    room: [u8; 16],
) -> (usize, bool) {
    let (mut exchanged, mut landed) = (0usize, false);
    // The viewer's own computers first (Curtis, 2026-10-30: "computers I own are much more
    // likely to be network colocated with me"), but never instead: a sibling that slept
    // through part of the room answers with less than the room holds, so its answer doesn't
    // end the search. Whatever it had shows at once; the room's own nodes, asked next, add
    // only what is newer, since chains sync as suffixes.
    if !theirs.is_empty() {
        match crate::net::sync::sync_room_with_first(state, speaker, theirs, room).await {
            Ok((_, stats)) => {
                exchanged += 1;
                crate::fold::fold_now(state, speaker).await;
                if stats.received > 0 {
                    landed = true;
                    if let Some(live) = state.live.get(&room) {
                        let _ = live.events.send(LiveEvent::Message);
                    }
                }
            }
            Err(e) => {
                tracing::debug!(speaker = %speaker, error = ?e, "room pull from a sibling failed")
            }
        }
    }
    // The room's own nodes, raced in the order given (net::race): a dark creator or speaker
    // costs the next one a head start, not a whole connect timeout.
    match crate::net::sync::sync_room_with_first(state, speaker, candidates, room).await {
        Ok((_, stats)) => {
            exchanged += 1;
            // Awaited, so the door's answer means the floor is current (a page that
            // read right after the pull found nothing, 2026-09-18).
            crate::fold::fold_now(state, speaker).await;
            if stats.received > 0 {
                landed = true;
            }
        }
        Err(e) => {
            tracing::debug!(speaker = %speaker, error = ?e, "room pull failed")
        }
    }
    (exchanged, landed)
}

/// The full-sync pull (ruling 6): every speaker's chain walked down from this node's floor
/// to its beginning, a budget's worth per exchange, from the creator's node - the room held
/// whole from then on, with the archive mark keeping it so. Bounded rounds; the beat's
/// ordinary pull keeps the top current afterwards.
pub async fn archive_pull(
    state: &AppState,
    root_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
) -> Result<usize> {
    let for_root = crate::pubkey::decode(root_hex).ok_or_else(|| anyhow!("bad root"))?;
    let author = crate::pubkey::decode(author_hex).ok_or_else(|| anyhow!("bad room author"))?;
    let mut endpoints = creator_endpoints(state, author_hex).await;
    // The creator's endpoints raced, staggered (net::race, 2026-10-31): the directory first, then
    // each round of each speaker's walk down, the last endpoint that served asked first.
    let room = *doc;
    let directory =
        crate::net::race::first(endpoints.clone(), crate::net::race::STAGGER, |endpoint| {
            let state = state.clone();
            async move {
                crate::net::fragment::fetch_room(&state, &endpoint, &author, &room, &for_root)
                    .await
                    .ok()
            }
        })
        .await;
    let mut speakers: Vec<String> =
        directory.map(|(_, list)| list.iter().map(hex::encode).collect()).unwrap_or_default();
    if !speakers.contains(&author_hex.to_string()) {
        speakers.push(author_hex.to_string());
    }
    let ask = crate::net::sync::Ask { ceiling: 0, below: ROOM_BUDGET };
    let mut pulled = 0usize;
    for speaker in speakers {
        if crate::identity::is_hosted(&state.node_db, &speaker).await.unwrap_or(false) {
            continue;
        }
        // one at a time: each round asks below the floor the last one left, so it needs that
        // round landed first.
        for _round in 0..64 {
            let received = match crate::net::sync::sync_room_with_first_asking(
                state, &speaker, &endpoints, room, ask,
            )
            .await
            {
                Ok((served, stats)) => {
                    if let Some(at) = endpoints.iter().position(|e| *e == served) {
                        let ep = endpoints.remove(at);
                        endpoints.insert(0, ep);
                    }
                    stats.received
                }
                Err(e) => {
                    tracing::debug!(speaker = %speaker, error = ?e, "archive pull failed");
                    0
                }
            };
            if received == 0 {
                break;
            }
            pulled += received as usize;
        }
        // Forced: a backfill moves the chain's floor, not its head, and the ordinary fold's
        // change gate watches heads.
        crate::fold::fold_now_forced(state, &speaker).await;
    }
    Ok(pulled)
}

// ---------------------------------------------------------------------------------------------
// The pulse: a busy room cycles in the feed (Curtis, 2026-09-18)

/// How long a room's last word, asked of its creator's node, is believed before asking again.
const PULSE_ASK_TTL_MS: i64 = 10 * 60 * 1000;
/// Rooms asked of their creators' nodes per pass: the pulse is periodic, not per word, on
/// purpose ("not every time somebody posts, because that could get expensive").
const PULSE_ASKS_PER_PASS: usize = 8;

/// When each room not held here was last asked (in memory: a memo that only paces dials).
static PULSED: std::sync::LazyLock<std::sync::Mutex<HashMap<(String, String), i64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// The room's newest word as its creator's node tells it: one entry over the fragment
/// lane, verified as signed and as this room's, its claimed time taken for the feed's
/// order and nothing else. No attribution check - the creator's node is the directory of
/// record (ruling 6), and a lie here misplaces a card, never a word.
async fn remote_latest(
    state: &AppState,
    viewer_hex: &str,
    author_hex: &str,
    doc: &[u8; 16],
) -> Option<i64> {
    let author = crate::pubkey::decode(author_hex)?;
    let for_root = crate::pubkey::decode(viewer_hex)?;
    // Raced, staggered (net::race, 2026-10-31): the first creator endpoint to answer is the answer.
    let room = *doc;
    let (_, (items, _)) = crate::net::race::first(
        creator_endpoints(state, author_hex).await,
        crate::net::race::STAGGER,
        |endpoint| {
            let state = state.clone();
            async move {
                crate::net::fragment::fetch_room_history(
                    &state,
                    &endpoint,
                    &author,
                    &room,
                    &for_root,
                    u64::MAX,
                    1,
                )
                .await
                .ok()
            }
        },
    )
    .await?;
    let mut newest: Option<i64> = None;
    for (_, bytes) in items {
        let Ok(signed) = ringtome_proto::SignedEntry::decode(&bytes) else { continue };
        if signed.verify().is_err() {
            continue;
        }
        let entry = signed.entry();
        if entry.chain.service != service::CHAT
            || entry.chain.instance != Some(*doc)
            || entry.entry_type != entry_type::CHAT_MESSAGE
        {
            continue;
        }
        let Payload::Inline(payload) = &entry.payload else { continue };
        let Ok(msg) = ChatMessage::decode(payload) else { continue };
        if msg.room_author != author {
            continue;
        }
        newest = Some(newest.map_or(entry.timestamp_ms, |n| n.max(entry.timestamp_ms)));
    }
    newest
}

/// The pass: every room in a feed here moves up to its last word. Rooms this node holds
/// are read off the memo, free; a room nobody here entered is asked of its creator's node,
/// a few per pass and each at most every ten minutes, so a busy room a reader only follows
/// still cycles - slowly, by design.
pub async fn pulse_pass(state: AppState) -> Result<()> {
    pulse(state, Pacing::Paced).await
}

/// The test beat's form: one pass that asks every due-or-not room now. Without it, a beat
/// raced the loop's own tick (field-found 2026-09-25, `chat_feed.cjs` red on CI): the rig's
/// 60s pulse asked the creator's node BEFORE the word was said, got nothing newer, and its
/// ten-minute memo turned the claim's beat - seconds later - into a silent skip. The pace
/// per pass still holds; only the memo is set aside.
pub async fn pulse_now(state: AppState) -> Result<()> {
    pulse(state, Pacing::Unpaced).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pacing {
    /// Each remote room at most every PULSE_ASK_TTL_MS.
    Paced,
    /// Every remote room asked this pass, whenever it was last asked.
    Unpaced,
}

async fn pulse(state: AppState, pacing: Pacing) -> Result<()> {
    let rows = crate::fanout::rooms_in_feeds(&state.node_db).await?;
    if rows.is_empty() {
        return Ok(());
    }
    let now = crate::clock::now_ms();
    // One question per room, whoever's feed it sits in: the newest row's time is the bar.
    let mut rooms: HashMap<(String, String), (String, i64)> = HashMap::new();
    for (reader, author, doc, published_ms) in rows {
        let slot = rooms.entry((author, doc)).or_insert((reader.clone(), published_ms));
        if published_ms > slot.1 {
            *slot = (reader, published_ms);
        }
    }
    let keys: Vec<(String, String)> = rooms.keys().cloned().collect();
    let local = latest_for_rooms(&state.node_db, &keys).await?;
    let mut asked = 0usize;
    // one at a time: the pulse is paced on purpose, PULSE_ASKS_PER_PASS rooms a pass and each at
    // most once per PULSE_ASK_TTL_MS; nobody waits on it
    for ((author, doc_hex), (reader, published_ms)) in rooms {
        let latest = match local.get(&(author.clone(), doc_hex.clone())) {
            Some(ms) => Some(*ms),
            None => {
                if asked >= PULSE_ASKS_PER_PASS {
                    continue;
                }
                let key = (author.clone(), doc_hex.clone());
                let due = pacing == Pacing::Unpaced
                    || PULSED
                        .lock()
                        .map(|m| m.get(&key).is_none_or(|t| now - *t > PULSE_ASK_TTL_MS))
                        .unwrap_or(true);
                if !due {
                    continue;
                }
                let Ok(Ok(doc)) = hex::decode(&doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice()))
                else {
                    continue;
                };
                asked += 1;
                if let Ok(mut m) = PULSED.lock() {
                    m.insert(key, now);
                }
                let latest = remote_latest(&state, &reader, &author, &doc).await;
                // While the creator's node is up, learn who speaks here (2026-09-29): a reader
                // who hasn't entered the room yet can still find it if that node goes dark.
                if latest.is_some()
                    && directory_learned_ms(&state.node_db, &author, &doc_hex)
                        .await
                        .is_none_or(|ms| now - ms > DIRECTORY_STALE_MS)
                {
                    directory_ask(&state, &reader, &author, &doc).await;
                }
                latest
            }
        };
        if let Some(ms) = latest {
            if ms > published_ms {
                crate::fanout::bump_room_time(&state.node_db, &author, &doc_hex, ms).await?;
            }
        }
    }
    Ok(())
}

/// The beat: every room a hosted persona opened lately, pulled. Slow and bounded on
/// purpose - live is slice 3's.
pub async fn sync_pass(state: AppState) -> Result<()> {
    let since = crate::clock::now_ms() - OPEN_ROOM_TTL_MS;
    let mut rows: Vec<(String, String, String)> = state
        .node_db
        .fetch_all(
            "SELECT root_pubkey, room_author, room_doc FROM rooms_open WHERE opened_ms > ?1
             ORDER BY synced_ms ASC LIMIT 32",
            (since,),
        )
        .await
        .context("listing open rooms")?;
    // An IM is never stale (CHAT.md, ruling 12): a room opened a week ago falls out of the
    // beat, which is right for a room one wandered into and wrong for the place a friend
    // leaves messages. The pair's chats stay on the beat whenever they were last looked at.
    let quiet: Vec<(String, String, String)> = state
        .node_db
        .fetch_all(
            "SELECT root_pubkey, room_author, room_doc FROM rooms_open WHERE opened_ms <= ?1
             ORDER BY synced_ms ASC LIMIT 32",
            (since,),
        )
        .await
        .context("listing the rooms off the beat")?;
    for (root, author, doc_hex) in quiet {
        let Ok(Ok(doc)) = hex::decode(&doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
            continue;
        };
        if is_im(&state, &author, &doc).await {
            rows.push((root, author, doc_hex));
        }
    }
    // one at a time: the beat is slow and bounded on purpose (this function's doc) - each room's
    // pull races its own nodes, and live chat is the live lane's
    for (root, author, doc_hex) in rows {
        let Ok(Ok(doc)) = hex::decode(&doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
            continue;
        };
        if !is_room(&state, &author, &doc).await {
            continue;
        }
        if let Err(e) = sync_room(&state, &root, &author, &doc).await {
            tracing::debug!(root = %root, room = %doc_hex, error = ?e, "room sync failed");
        }
    }
    Ok(())
}

/// The test beat's form: every room this persona opened, pulled now.
pub async fn sync_open_rooms(state: &AppState, root_hex: &str) -> Result<usize> {
    let rows: Vec<(String, String)> = state
        .node_db
        .fetch_all(
            "SELECT room_author, room_doc FROM rooms_open WHERE root_pubkey = ?1",
            (root_hex,),
        )
        .await
        .context("listing a persona's open rooms")?;
    let mut n = 0;
    // one at a time: the test beat, whose callers want every room pulled and a count they can
    // reason about
    for (author, doc_hex) in rows {
        let Ok(Ok(doc)) = hex::decode(&doc_hex).map(|b| <[u8; 16]>::try_from(b.as_slice())) else {
            continue;
        };
        n += sync_room(state, root_hex, &author, &doc).await?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-21: every root ever beaconed stayed in the map, so a stranger naming a fresh
    /// one per frame grew it for as long as the topic lived. Now the stale go, and it is
    /// bounded.
    #[test]
    fn a_rooms_presence_holds_only_who_is_still_here() {
        let mut map = HashMap::new();
        note_beacon(&mut map, "old", None, 0);
        note_beacon(&mut map, "new", Some(true), PRESENCE_TTL_MS);
        assert!(!map.contains_key("old"), "a beacon past the TTL is gone");
        assert_eq!(map["new"].typing_ms, PRESENCE_TTL_MS);
        let now = PRESENCE_TTL_MS + 1;
        for n in 0..PRESENCE_KEPT * 2 {
            note_beacon(&mut map, &format!("fresh-{n}"), None, now);
        }
        assert_eq!(map.len(), PRESENCE_KEPT, "bounded, however many roots are named");
        note_beacon(&mut map, "new", Some(false), now);
        assert_eq!(map["new"].typing_ms, 0, "one already here is still heard");
    }

    /// A reaction is one emoji or one sticker, and nothing else (2026-09-28): a sticker is exactly one
    /// picture embed - the speaker's own private picture when said, a public picture once baked (or
    /// when it is somebody else's sticker being added to).
    #[test]
    fn a_reaction_is_one_emoji_or_one_sticker() {
        let twin = format!(
            "/ringtome/user/{}/doc/{}/body/media.avif",
            hex::encode([3u8; 32]),
            "ab".repeat(16)
        );
        let private = format!(
            "/api/identity/{}/docs/{}/body/s.avif",
            hex::encode([3u8; 32]),
            "cd".repeat(16)
        );
        assert!(is_reaction(":heart:", false) && is_reaction(":heart:", true));
        assert!(is_reaction(&format!("![sticker]({twin})"), true), "a baked sticker");
        assert!(
            is_reaction(&format!("![sticker]({private})"), false),
            "a fresh one, before the bake"
        );
        assert!(!is_reaction(&format!("![sticker]({private})"), true), "never private once said");
        for not in [
            format!("look ![sticker]({twin})"),
            format!("![sticker]({twin}) ![again]({twin})"),
            "![sticker](https://example.com/x.png)".to_string(),
            "hello".to_string(),
            format!("[sticker]({twin})"),
        ] {
            assert!(!is_reaction(&not, false), "{not}");
        }
    }

    #[test]
    fn the_budget_has_no_knob_outside_the_rig() {
        assert_eq!(ROOM_BUDGET, 10_000);
        assert!(room_budget() >= 1);
    }

    #[test]
    fn a_message_seals_and_opens_under_the_room_key() {
        let key = [9u8; 32];
        let sealed = crate::record::private::seal_post_body(&key, b"the quiet one").unwrap();
        let msg = ChatMessage {
            room_author: [1u8; 32],
            body: sealed,
            sealed: true,
            refs: Vec::new(),
            mentions: Vec::new(),
            reacts_to: None,
            retracts: None,
            edits: None,
            notice: None,
            made_with: None,
        };
        let back = ChatMessage::decode(&msg.encode().unwrap()).unwrap();
        assert_eq!(
            crate::record::private::open_post_body(&back.body, &key).unwrap(),
            b"the quiet one"
        );
        assert!(
            crate::record::private::open_post_body(&back.body, &[8u8; 32]).is_none(),
            "the wrong key opens nothing"
        );
    }

    /// Everything that names a speaker SEEKS (node rung 71): the bank's three reads, and the
    /// fold's lookups of one speaker's entry by hash (take-back, edit, still-there). Before the
    /// `_by_speaker` indexes each scanned the node's whole room lanes; a scan over test-sized
    /// data is fast, so the shape is asserted, not the time.
    #[tokio::test]
    async fn speaker_reads_seek() {
        let db = crate::db::test_node_db().await;
        for (sql, n) in [
            (LINES_BY, 1),
            (REACTIONS_BY, 1),
            (REACTIONS_TO, 1),

            ("SELECT 1 FROM room_messages WHERE speaker_root = ?1 AND entry_hash = ?2", 2),
            ("UPDATE room_reactions SET withdrawn = 1 WHERE speaker_root = ?1 AND entry_hash = ?2", 2),
        ] {
            let explain = format!("EXPLAIN QUERY PLAN {sql}");
            let rows: Vec<(i64, i64, i64, String)> = if n == 1 {
                db.fetch_all(&explain, ("s",)).await.unwrap()
            } else {
                db.fetch_all(&explain, ("s", vec![0u8])).await.unwrap()
            };
            let plan: String =
                rows.iter().map(|(_, _, _, d)| d.as_str()).collect::<Vec<_>>().join(" | ");
            assert!(!plan.contains("SCAN "), "a speaker's read must not scan, got: {plan}");
            assert!(!plan.contains("ephemeral"), "nor build a throwaway index, got: {plan}");
            assert!(plan.contains("_by_speaker"), "it seeks by the speaker, got: {plan}");
        }
    }

    /// Node rung 71 on a node with chat in it: the lanes keep their rows, and the bank's three
    /// reads find them through the new indexes - a reaction counted to the line it answers, in
    /// its own room, and never the speaker's own.
    #[tokio::test]
    async fn node_rung_71_climbs_onto_a_room_with_lines_and_reactions() {
        let db = crate::db::test_memory_db().await;
        let at = crate::migrations::NODE
            .iter()
            .position(|r| r.version == 71)
            .expect("rung 71 is on the ladder");
        crate::migrations::climb(&db, &crate::migrations::NODE[..at], "node").await.unwrap();
        db.execute(
            "INSERT INTO room_messages (room_author, room_doc, speaker_root, speaker_leaf, seq,
                                        said_ms, entry_hash, body, noted_ms)
             VALUES ('ra', 'rd', 'aa', 'aa', 0, 10, X'01', X'', 10)",
            (),
        )
        .await
        .unwrap();
        for (speaker, seq, hash) in [("bb", 0, vec![2u8]), ("aa", 1, vec![3u8])] {
            db.execute(
                "INSERT INTO room_reactions (room_author, room_doc, target_hash, speaker_root,
                                             speaker_leaf, seq, said_ms, entry_hash, body, noted_ms)
                 VALUES ('ra', 'rd', X'01', ?1, ?1, ?2, 20, ?3, X'', 20)",
                (speaker, seq, hash),
            )
            .await
            .unwrap();
        }
        crate::migrations::climb(&db, crate::migrations::NODE, "node").await.unwrap();
        assert_eq!(lines_by(&db, "aa").await.unwrap(), [("01".to_string(), 10)]);
        assert_eq!(reactions_by(&db, "bb").await.unwrap(), [("02".to_string(), 20)]);
        assert_eq!(
            reactions_to(&db, "aa").await.unwrap(),
            [("02".to_string(), 20, "bb".to_string())],
            "bb's reaction to aa's line, and not aa's own"
        );
    }

    /// A room's latest word is one seek on its room index, never the node's every message.
    #[tokio::test]
    async fn a_rooms_latest_word_seeks_its_room() {
        let db = crate::db::test_node_db().await;
        let plan: Vec<(i64, i64, i64, String)> = db
            .fetch_all(&format!("EXPLAIN QUERY PLAN {LATEST_IN_ROOM}"), ("a", "d"))
            .await
            .unwrap();
        let plan = plan.into_iter().map(|r| r.3).collect::<Vec<_>>().join(" | ");
        assert!(
            plan.contains("room_messages_by_room (room_author=? AND room_doc=?)"),
            "the room's own index, got: {plan}"
        );
        assert!(!plan.contains("SCAN room_messages"), "never every message, got: {plan}");
    }

    /// Node rung 74 on rows already here: room_messages_by_doc serves this module's lookup.
    #[tokio::test]
    async fn node_rung_74_room_messages_by_doc_seeks_and_finds_its_rows() {
        let db = crate::db::test_memory_db().await;
        let at = crate::migrations::NODE
            .iter()
            .position(|r| r.version == 74)
            .expect("rung 74 is on the ladder");
        crate::migrations::climb(&db, &crate::migrations::NODE[..at], "node").await.unwrap();
        db.execute(
            "INSERT INTO room_messages (room_author, room_doc, speaker_root, speaker_leaf, seq,
                                        said_ms, entry_hash, body, noted_ms)
             VALUES ('ra', '07070707070707070707070707070707', 's', 's', 0, 1, X'01', X'', 1)",
            (),
        )
        .await
        .unwrap();
        crate::migrations::climb(&db, crate::migrations::NODE, "node").await.unwrap();
        let n = if HELD_ROOM_AUTHOR.contains("?2") { 2 } else { 1 };
        let rows: Vec<(i64, i64, i64, String)> = db
            .fetch_all(
                &format!("EXPLAIN QUERY PLAN {}", HELD_ROOM_AUTHOR),
                vec![turso::Value::Text("x".into()); n],
            )
            .await
            .unwrap();
        let plan = rows.into_iter().map(|r| r.3).collect::<Vec<_>>().join(" | ");
        assert!(
            plan.contains("room_messages_by_doc (room_doc=?)"),
            "seeks room_messages_by_doc (room_doc=?), got: {plan}"
        );
        assert_eq!(room_author_of(&db, &[7u8; 16]).await.unwrap(), Some("ra".into()));
        assert_eq!(room_author_of(&db, &[0u8; 16]).await.unwrap(), None);
    }
}
