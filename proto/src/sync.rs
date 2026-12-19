//! Sync protocol v1: the wire messages.
//!
//! Ringtome sync is a pull: the requester sends `Hello` describing what it holds (per-chain
//! `[floor..head]` ranges - ranges, not high-water marks, because content chains may be held
//! shallow; see PROJECT_PLAN, Shallow Sync), the responder streams `Entry` frames the requester
//! lacks - **identity chains strictly first**, so the authority context always precedes the
//! content it validates - and finishes with `Done`. A bidirectional sync is two pulls.
//!
//! This module is messages only - encode/decode over the canonical CBOR core, strict in both
//! directions. Transport (iroh streams, length-prefix framing) and the validation gate live in
//! the node; a message decoding successfully says nothing about whether its contents should be
//! believed.
//!
//! Wire shape: each message is a canonical CBOR array `[tag, ...slots]`:
//!
//! | tag | message | slots, in order                                                     |
//! |-----|---------|---------------------------------------------------------------------|
//! | 0   | Hello   | root, frontiers, proof, wanted, [ceiling, below], instances, key proofs, version, crowd, name, about |
//! | 1   | Entry   | bstr envelope bytes (opaque; the author's exact bytes)              |
//! | 2   | Done    | -                                                                   |
//!
//! **Messages grow by appending slots, and a reader skips the slots it does not know.** This
//! is the rule that lets nodes on different releases talk (2026-09-23; before it, each of the
//! Hello's four later slots had been a silent break, survivable only because every node was
//! rebuilt from one tree). A reader requires the slots its own version was born with and takes
//! any it recognises after those; an absent slot means its pre-slot default; anything past the
//! last slot it knows is skipped, whatever its shape. So a newer sender's Hello decodes on an
//! older node, and an older sender's on a newer one. Slots are never removed, reordered or
//! given a new meaning - that is a *breaking* change, and a breaking change is a new ALPN
//! string ([`SYNC_ALPN`]), which two endpoints on different tables simply fail to negotiate.
//! Protocol *version* therefore lives in the ALPN; the app version rides in the Hello as a
//! fact about the peer, never as a switch.

use crate::cbor::{Reader, Writer};
use crate::entry::MAX_ENTRY_BYTES;
use crate::error::ProtoError;

/// ALPN for sync connections. The trailing `/0` is the protocol version.
pub const SYNC_ALPN: &[u8] = b"ringtome/sync/0";

/// Hard cap on one framed message. Entries are capped at 16 KiB; a Hello for an absurdly
/// key-rich identity still fits comfortably.
pub const MAX_SYNC_FRAME_BYTES: usize = 256 * 1024;

/// Hard cap on frontier count in one Hello (chains per identity = keys x services; the design
/// center is single digits).
pub const MAX_FRONTIERS: usize = 4096;

/// Cap on a Hello's `wanted` service list - generous against the registry's real size
/// (single digits), tight against a frame stuffed with garbage.
pub const MAX_WANTED_SERVICES: usize = 32;

/// Cap on a Hello's `instances` list: a room-scoped exchange names one room, a few at most.
pub const MAX_WANTED_INSTANCES: usize = 32;

const TAG_HELLO: u64 = 0;
const TAG_ENTRY: u64 = 1;
const TAG_DONE: u64 = 2;

/// The slots each message needs to be one at all: the tag plus what the first release of the
/// table required. Anything after these is optional and skippable.
const HELLO_MIN_ARITY: u64 = 4;
const ENTRY_MIN_ARITY: u64 = 2;
const DONE_MIN_ARITY: u64 = 1;
/// How many slots this build writes for a Hello, and the last one it reads.
const HELLO_ARITY: u64 = 12;

/// Cap on the version slot's text: a semver string is a dozen characters, and a page of it
/// is not a version.
pub const MAX_VERSION_LEN: usize = 64;

/// Cap on the name slot: the node's device-name cap (plans/NETWORK.md).
pub const MAX_NAME_LEN: usize = 120;

/// Caps on the about slot's words: a client's short name, a device's kind.
pub const MAX_CLIENT_LEN: usize = 32;
pub const MAX_DEVICE_LEN: usize = 16;

/// The about slot (plans/NETWORK.md, 2026-10-17): debug facts about the sending machine, for the
/// other side's machine table - which client it runs (`hdt`, unless someone built another), what
/// kind of device it is (`android`, `mac`, `windows`, `linux`, `server`), and how many accounts and
/// personas it carries. Facts, never switches: nothing in the exchange branches on them. Default -
/// empty words, zero counts - from a sender that predates the slot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct About {
    pub client: String,
    pub device: String,
    pub users: u64,
    pub personas: u64,
}

/// Cap on the holders one Hello refers (plans/CROWD.md, ruling 2): a handful to try, never a
/// directory of the persona's readers.
pub const MAX_HOLDERS: usize = 8;

/// The crowd slot (plans/CROWD.md, 2026-10-11): how a popular persona comes to be served by
/// the nodes of the people who follow it. Each half is said by one side of the exchange.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Crowd {
    /// The REQUESTER's word: "I serve this persona to strangers too" - it holds the persona
    /// under a follow it may answer for (the node's crowd rule, ruling 1). The responder
    /// keeps it beside the ask, and refers others to it.
    pub holds: bool,
    /// The RESPONDER's word: other nodes that said `holds` for this persona lately, endpoint
    /// ids, at most [`MAX_HOLDERS`]. Somewhere else to ask, nothing more: whatever a holder
    /// answers is validated against the root like any other answer.
    pub holders: Vec<[u8; 32]>,
}

/// The close reason a node refusing a connection at its admission ceiling sends: `busy`, and
/// since the busy referral (plans/CROWD.md, ruling 3, 2026-10-13) a CBOR list after it - for
/// each of the few personas this node authors that most nodes ask about, a few of their
/// holders. Admission refuses before any Hello, so it can't know which persona was wanted;
/// one short list per persona lets the refused take the one it came for. A bare `busy` (every
/// node before this) decodes as no referrals.
pub const BUSY: &[u8] = b"busy";

/// Personas one busy referral names (ruling 3): the three most asked about.
pub const MAX_BUSY_PERSONAS: usize = 3;

/// Holders named per persona in a busy referral (ruling 3). Three personas by four holders is
/// about 480 bytes, well inside one close frame.
pub const MAX_BUSY_HOLDERS: usize = 4;

/// One persona's referral in a busy close: its root, and holders to ask instead.
pub type BusyReferral = ([u8; 32], Vec<[u8; 32]>);

/// The busy close reason: `busy`, then `[[root, [holder, ...]], ...]` when there is anything
/// to refer. Truncates to the caps rather than failing - a refusal must always be sayable.
pub fn encode_busy(referrals: &[BusyReferral]) -> Vec<u8> {
    let mut out = BUSY.to_vec();
    let named: Vec<&BusyReferral> =
        referrals.iter().filter(|(_, h)| !h.is_empty()).take(MAX_BUSY_PERSONAS).collect();
    if named.is_empty() {
        return out;
    }
    let mut w = Writer::new();
    w.array(named.len() as u64);
    for (root, holders) in named {
        w.array(2);
        w.bytes(root);
        let holders = &holders[..holders.len().min(MAX_BUSY_HOLDERS)];
        w.array(holders.len() as u64);
        for h in holders {
            w.bytes(h);
        }
    }
    out.extend(w.into_bytes());
    out
}

/// Read a close reason as a busy referral: `None` when it isn't a busy close at all, an empty
/// list for a bare `busy` or one whose list doesn't parse within the caps (a refusal is still
/// a refusal; only the referral is lost).
pub fn decode_busy(reason: &[u8]) -> Option<Vec<BusyReferral>> {
    let rest = reason.strip_prefix(BUSY)?;
    if rest.is_empty() {
        return Some(Vec::new());
    }
    let parse = || -> Result<Vec<BusyReferral>, ProtoError> {
        let mut r = Reader::new(rest);
        let n = r.array()?;
        if n > MAX_BUSY_PERSONAS as u64 {
            return Err(ProtoError::BadEntry("too many personas in a busy referral"));
        }
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            if r.array()? != 2 {
                return Err(ProtoError::BadEntry("a busy referral is [root, holders]"));
            }
            let root = r.bytes_fixed::<32>()?;
            let m = r.array()?;
            if m > MAX_BUSY_HOLDERS as u64 {
                return Err(ProtoError::BadEntry("too many holders in a busy referral"));
            }
            let mut holders = Vec::with_capacity(m as usize);
            for _ in 0..m {
                holders.push(r.bytes_fixed::<32>()?);
            }
            out.push((root, holders));
        }
        r.finish()?;
        Ok(out)
    };
    Some(parse().unwrap_or_default())
}

/// One chain's held range: this peer holds entries `floor..=head` of `(author, service)`.
/// A follow may hold only a suffix of a content chain (`floor > 0`, PROJECT_PLAN's Peeks, ruling 8);
/// the wire carried the floor from the first build, before any node held less than a whole chain,
/// because retrofitting shallowness into a dense-from-zero format would have been a protocol break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frontier {
    pub author: [u8; 32],
    pub service: u32,
    /// The chain's instance, for a per-instance service (`entry::ChainId`); none for every
    /// service with one chain per key. On the wire a sixth element, absent when none.
    pub instance: Option<[u8; 16]>,
    pub floor: u64,
    pub head: u64,
    /// The entry hash AT `head`. Seq says how far a chain goes; this says which chain it is.
    ///
    /// Two chains that forked carry the same `head` and different entries, so a peer comparing
    /// ranges alone sees agreement where there is a divergence. Carrying the anchor makes the
    /// advertised frontier a thing the receiver can fingerprint and compare against its own
    /// (`net::frontier`), rather than a number it can only subtract. Canon's own name for the
    /// tuple is `(chain, seq, head_hash)`.
    pub head_hash: [u8; 32],
}

/// Domain tag for member proofs.
pub const DOMAIN_MEMBER_PROOF: &[u8] = b"ringtome-v0/member-proof";
/// The room-key proof's domain (CHAT.md; Curtis, 2026-09-20): a sealed room marked onward
/// hands its chains to whoever can show they hold the key that opens them. The words are
/// ciphertext to everyone else anyway, and the key travels the trust web the author asked
/// for - so the proof, not the creator's own trust list, is the gate.
pub const DOMAIN_ROOM_KEY_PROOF: &[u8] = b"ringtome-v0/room-key-proof";

/// A keyed hash over the room, bound to both ends of this connection - the member proof's
/// idiom, with a shared secret in place of a signature. Bound to the endpoints so it is
/// worthless to anyone who overhears it: a different dialer cannot present it (the endpoint
/// it names is authenticated by the connection), and a different server will not accept it.
pub fn room_key_proof(
    room_key: &[u8; 32],
    instance: &[u8; 16],
    prover_endpoint: &[u8; 32],
    verifier_endpoint: &[u8; 32],
) -> [u8; 32] {
    let mut p = DOMAIN_ROOM_KEY_PROOF.to_vec();
    p.extend_from_slice(instance);
    p.extend_from_slice(prover_endpoint);
    p.extend_from_slice(verifier_endpoint);
    *blake3::keyed_hash(room_key, &p).as_bytes()
}

/// Proof that the sender of a Hello is one of the identity's own nodes: its leaf key signs a
/// statement **channel-bound** to this exact connection (both endpoint ids are in the preimage,
/// and iroh's transport authenticates them), so the proof cannot be replayed elsewhere. Private
/// chains are exchanged only with peers whose proof verifies against an Active leaf in the
/// verifier's own tree - the plan's "the transport identity IS the authorization," implemented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberProof {
    pub leaf: [u8; 32],
    pub sig: [u8; 64],
}

fn member_proof_preimage(
    root: &[u8; 32],
    prover_endpoint: &[u8; 32],
    verifier_endpoint: &[u8; 32],
) -> Vec<u8> {
    let mut p = DOMAIN_MEMBER_PROOF.to_vec();
    p.extend_from_slice(root);
    p.extend_from_slice(prover_endpoint);
    p.extend_from_slice(verifier_endpoint);
    p
}

impl MemberProof {
    pub fn create(
        root: &[u8; 32],
        prover_endpoint: &[u8; 32],
        verifier_endpoint: &[u8; 32],
        leaf_key: &ed25519_dalek::SigningKey,
    ) -> Self {
        use ed25519_dalek::Signer;
        let preimage = member_proof_preimage(root, prover_endpoint, verifier_endpoint);
        Self { leaf: leaf_key.verifying_key().to_bytes(), sig: leaf_key.sign(&preimage).to_bytes() }
    }

    /// Verify the signature binds (root, this connection). Says nothing about whether `leaf` is
    /// actually in the tree - the caller checks that against its own Crown, which is the part
    /// that makes it authorization.
    pub fn verify(
        &self,
        root: &[u8; 32],
        prover_endpoint: &[u8; 32],
        verifier_endpoint: &[u8; 32],
    ) -> Result<(), ProtoError> {
        let vk = ed25519_dalek::VerifyingKey::from_bytes(&self.leaf)
            .map_err(|_| ProtoError::BadEntry("member proof leaf is not a valid key"))?;
        let preimage = member_proof_preimage(root, prover_endpoint, verifier_endpoint);
        vk.verify_strict(&preimage, &ed25519_dalek::Signature::from_bytes(&self.sig))
            .map_err(|_| ProtoError::BadSignature)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum SyncMessage {
    /// "Here is the identity I want, what I already hold, and (optionally) proof that I am one
    /// of its own nodes." Without a valid proof the exchange covers public chains only.
    Hello {
        root: [u8; 32],
        frontiers: Vec<Frontier>,
        proof: Option<MemberProof>,
        /// The scope: which services this EXCHANGE is about (2026-08-25, the scoped sync
        /// Hello - PROJECT_PLAN's Discovery's headers depth). Empty means every service, which is both
        /// the pre-scoping wire shape (arity-4 Hellos decode to empty) and the ordinary
        /// full sync. Non-empty scopes the whole exchange, both directions: each side
        /// serves and claims only the named services - scoping only ever NARROWS what the
        /// unscoped exchange would have carried, never widens it.
        wanted: Vec<u32>,
        /// The depth slot (PROJECT_PLAN's Peeks, slice 5, the follow ceiling). `ceiling`: for a content
        /// chain the requester holds nothing of, send at most this many NEWEST entries - a
        /// suffix, whose oldest entry's `prev_hash` commits to the prefix. `below`: for a
        /// chain the requester holds from a floor above zero, also send up to this many
        /// entries directly beneath that floor - scrollback's backfill. Zero is "whole", the
        /// pre-ceiling shape (arity-5 Hellos decode to zeros).
        ceiling: u64,
        below: u64,
        /// The instance scope (CHAT.md, ruling 4): when non-empty, the exchange carries a
        /// per-instance service's chains only for these instances - a room's lane, and
        /// nothing of the persona's other rooms - while chains with no instance (the
        /// identity and profile the room's readers need) ride as the service scope allows.
        ///
        /// `key_proofs` (2026-09-20) answers the sealed room's door with the key instead of
        /// with a persona: `(instance, proof)` for each room whose key this node holds, as
        /// [`room_key_proof`] computes it. An onward room's chains go to whoever shows one.
        /// Empty is every instance, the pre-rooms wire shape (arity-6 Hellos decode to it).
        instances: Vec<[u8; 16]>,
        key_proofs: Vec<([u8; 16], [u8; 32])>,
        /// The sender's app version (2026-09-23), a fact rather than a switch: nothing in the
        /// exchange branches on it, but the receiver can say "this peer runs 0.4 and I run
        /// 0.1" when something disagrees. Empty from a sender that predates the slot.
        version: String,
        /// The crowd slot (2026-10-11): who holds this persona besides its author. Default -
        /// holds nothing, refers nobody - from a sender that predates it.
        crowd: Crowd,
        /// The sender's machine name (plans/NETWORK.md, ruling 1): what its operator named it,
        /// else its hostname - a label for the other side's machine table, conferring nothing.
        /// Empty from a sender that predates the slot.
        name: String,
        /// The about slot (2026-10-17): see [`About`].
        about: About,
    },
    /// One signed envelope, byte-exact. Opaque at this layer.
    Entry(Vec<u8>),
    /// End of this direction's stream.
    Done,
}

impl SyncMessage {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let mut w = Writer::new();
        match self {
            SyncMessage::Hello {
                root,
                frontiers,
                proof,
                wanted,
                ceiling,
                below,
                instances,
                key_proofs,
                version,
                crowd,
                name,
                about,
            } => {
                if frontiers.len() > MAX_FRONTIERS {
                    return Err(ProtoError::BadEntry("too many frontiers"));
                }
                if wanted.len() > MAX_WANTED_SERVICES {
                    return Err(ProtoError::BadEntry("too many wanted services"));
                }
                if instances.len() > MAX_WANTED_INSTANCES {
                    return Err(ProtoError::BadEntry("too many wanted instances"));
                }
                if key_proofs.len() > MAX_WANTED_INSTANCES {
                    return Err(ProtoError::BadEntry("too many key proofs"));
                }
                if version.len() > MAX_VERSION_LEN {
                    return Err(ProtoError::BadEntry("version text too long"));
                }
                if crowd.holders.len() > MAX_HOLDERS {
                    return Err(ProtoError::BadEntry("too many holders"));
                }
                if name.len() > MAX_NAME_LEN {
                    return Err(ProtoError::BadEntry("name text too long"));
                }
                if about.client.len() > MAX_CLIENT_LEN || about.device.len() > MAX_DEVICE_LEN {
                    return Err(ProtoError::BadEntry("about text too long"));
                }
                // Every slot, every time: since readers skip what they don't know, there is no
                // longer a reason to shorten the frame by leaving trailing empties off.
                w.array(HELLO_ARITY);
                w.uint(TAG_HELLO);
                w.bytes(root);
                w.array(frontiers.len() as u64);
                for f in frontiers {
                    if f.floor > f.head {
                        return Err(ProtoError::BadEntry("frontier floor above head"));
                    }
                    w.array(if f.instance.is_some() { 6 } else { 5 });
                    w.bytes(&f.author);
                    w.uint(u64::from(f.service));
                    w.uint(f.floor);
                    w.uint(f.head);
                    w.bytes(&f.head_hash);
                    if let Some(instance) = &f.instance {
                        w.bytes(instance);
                    }
                }
                // Proof slot: empty array = anonymous, [leaf, sig] = member claim.
                match proof {
                    None => w.array(0),
                    Some(p) => {
                        w.array(2);
                        w.bytes(&p.leaf);
                        w.bytes(&p.sig);
                    }
                }
                // The scope slot: empty array = every service (the proof slot's idiom).
                w.array(wanted.len() as u64);
                for service in wanted {
                    w.uint(u64::from(*service));
                }
                // The depth slot: [ceiling, below].
                w.array(2);
                w.uint(*ceiling);
                w.uint(*below);
                // The instance slot: empty is every instance; non-empty is a room-scoped exchange.
                w.array(instances.len() as u64);
                for i in instances {
                    w.bytes(i);
                }
                // The key slot (2026-09-20): `(instance, proof)` for each room whose key this
                // node can show.
                w.array(key_proofs.len() as u64);
                for (instance, proof) in key_proofs {
                    w.array(2);
                    w.bytes(instance);
                    w.bytes(proof);
                }
                // The version slot (2026-09-23).
                w.text(version);
                // The crowd slot (2026-10-11): [holds, [holder, ...]].
                w.array(2);
                w.uint(u64::from(crowd.holds));
                w.array(crowd.holders.len() as u64);
                for h in &crowd.holders {
                    w.bytes(h);
                }
                // The name slot (2026-10-17).
                w.text(name);
                // The about slot (2026-10-17): [client, device, users, personas].
                w.array(4);
                w.text(&about.client);
                w.text(&about.device);
                w.uint(about.users);
                w.uint(about.personas);
            }
            SyncMessage::Entry(bytes) => {
                if bytes.len() > MAX_ENTRY_BYTES {
                    return Err(ProtoError::BadEntry("entry exceeds size limit"));
                }
                w.array(2);
                w.uint(TAG_ENTRY);
                w.bytes(bytes);
            }
            SyncMessage::Done => {
                w.array(1);
                w.uint(TAG_DONE);
            }
        }
        Ok(w.into_bytes())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() > MAX_SYNC_FRAME_BYTES {
            return Err(ProtoError::BadEntry("sync frame exceeds size limit"));
        }
        let mut r = Reader::new(bytes);
        let arity = r.array()?;
        let tag = r.uint()?;
        let msg = match tag {
            TAG_HELLO if arity >= HELLO_MIN_ARITY => {
                let root = r.bytes_fixed::<32>()?;
                let n = r.array()?;
                if n > MAX_FRONTIERS as u64 {
                    return Err(ProtoError::BadEntry("too many frontiers"));
                }
                let mut frontiers = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let arity = r.array()?;
                    if arity != 5 && arity != 6 {
                        return Err(ProtoError::BadEntry(
                            "frontier must be [author, service, floor, head, head_hash] or that plus instance",
                        ));
                    }
                    let author = r.bytes_fixed::<32>()?;
                    let service = u32::try_from(r.uint()?)
                        .map_err(|_| ProtoError::BadEntry("service id out of range"))?;
                    let floor = r.uint()?;
                    let head = r.uint()?;
                    if floor > head {
                        return Err(ProtoError::BadEntry("frontier floor above head"));
                    }
                    let head_hash = r.bytes_fixed::<32>()?;
                    let instance = if arity == 6 { Some(r.bytes_fixed::<16>()?) } else { None };
                    frontiers.push(Frontier { author, service, instance, floor, head, head_hash });
                }
                let proof = match r.array()? {
                    0 => None,
                    2 => Some(MemberProof {
                        leaf: r.bytes_fixed::<32>()?,
                        sig: r.bytes_fixed::<64>()?,
                    }),
                    _ => return Err(ProtoError::BadEntry("proof must be [] or [leaf, sig]")),
                };
                // Arity 4 is the pre-scoping shape: an unscoped Hello. Kept decodable so
                // old frames and captures still read; encode always writes every slot (`HELLO_ARITY`).
                let wanted = if arity >= 5 {
                    let n = r.array()?;
                    if n > MAX_WANTED_SERVICES as u64 {
                        return Err(ProtoError::BadEntry("too many wanted services"));
                    }
                    let mut wanted = Vec::with_capacity(n as usize);
                    for _ in 0..n {
                        wanted.push(
                            u32::try_from(r.uint()?)
                                .map_err(|_| ProtoError::BadEntry("service id out of range"))?,
                        );
                    }
                    wanted
                } else {
                    Vec::new()
                };
                // Arity 6 carries the depth slot; older shapes mean "whole".
                let (ceiling, below) = if arity >= 6 {
                    if r.array()? != 2 {
                        return Err(ProtoError::BadEntry("depth must be [ceiling, below]"));
                    }
                    (r.uint()?, r.uint()?)
                } else {
                    (0, 0)
                };
                // Arity 7 carries the instance scope (CHAT.md, ruling 4); arity 8 the key
                // proofs beside it (2026-09-20).
                let instances = if arity >= 7 {
                    let n = r.array()?;
                    if n > MAX_WANTED_INSTANCES as u64 {
                        return Err(ProtoError::BadEntry("too many wanted instances"));
                    }
                    let mut list = Vec::with_capacity(n as usize);
                    for _ in 0..n {
                        list.push(r.bytes_fixed::<16>()?);
                    }
                    list
                } else {
                    Vec::new()
                };
                let key_proofs = if arity >= 8 {
                    let n = r.array()?;
                    if n > MAX_WANTED_INSTANCES as u64 {
                        return Err(ProtoError::BadEntry("too many key proofs"));
                    }
                    let mut list = Vec::with_capacity(n as usize);
                    for _ in 0..n {
                        if r.array()? != 2 {
                            return Err(ProtoError::BadEntry("a key proof is [instance, proof]"));
                        }
                        list.push((r.bytes_fixed::<16>()?, r.bytes_fixed::<32>()?));
                    }
                    list
                } else {
                    Vec::new()
                };
                // Arity 9 carries the sender's version (2026-09-23); older shapes say nothing.
                let version = if arity >= 9 {
                    let text = r.text()?;
                    if text.len() > MAX_VERSION_LEN {
                        return Err(ProtoError::BadEntry("version text too long"));
                    }
                    text.to_string()
                } else {
                    String::new()
                };
                // Arity 10 carries the crowd slot (2026-10-11); older shapes hold and refer
                // nothing.
                let crowd = if arity >= 10 {
                    if r.array()? != 2 {
                        return Err(ProtoError::BadEntry("crowd must be [holds, holders]"));
                    }
                    let holds = match r.uint()? {
                        0 => false,
                        1 => true,
                        _ => return Err(ProtoError::BadEntry("holds is 0 or 1")),
                    };
                    let n = r.array()?;
                    if n > MAX_HOLDERS as u64 {
                        return Err(ProtoError::BadEntry("too many holders"));
                    }
                    let mut holders = Vec::with_capacity(n as usize);
                    for _ in 0..n {
                        holders.push(r.bytes_fixed::<32>()?);
                    }
                    Crowd { holds, holders }
                } else {
                    Crowd::default()
                };
                // Arity 11 carries the sender's name (2026-10-17); older shapes say nothing.
                let name = if arity >= 11 {
                    let text = r.text()?;
                    if text.len() > MAX_NAME_LEN {
                        return Err(ProtoError::BadEntry("name text too long"));
                    }
                    text.to_string()
                } else {
                    String::new()
                };
                // Arity 12 carries the about slot (2026-10-17); older shapes say nothing.
                let about = if arity >= 12 {
                    if r.array()? != 4 {
                        return Err(ProtoError::BadEntry(
                            "about must be [client, device, users, personas]",
                        ));
                    }
                    let client = r.text()?.to_string();
                    let device = r.text()?.to_string();
                    if client.len() > MAX_CLIENT_LEN || device.len() > MAX_DEVICE_LEN {
                        return Err(ProtoError::BadEntry("about text too long"));
                    }
                    About { client, device, users: r.uint()?, personas: r.uint()? }
                } else {
                    About::default()
                };
                skip_trailing(&mut r, arity, HELLO_ARITY)?;
                SyncMessage::Hello {
                    root,
                    frontiers,
                    proof,
                    wanted,
                    ceiling,
                    below,
                    instances,
                    key_proofs,
                    version,
                    crowd,
                    name,
                    about,
                }
            }
            TAG_ENTRY if arity >= ENTRY_MIN_ARITY => {
                let b = r.bytes()?;
                if b.len() > MAX_ENTRY_BYTES {
                    return Err(ProtoError::BadEntry("entry exceeds size limit"));
                }
                skip_trailing(&mut r, arity, ENTRY_MIN_ARITY)?;
                SyncMessage::Entry(b.to_vec())
            }
            TAG_DONE if arity >= DONE_MIN_ARITY => {
                skip_trailing(&mut r, arity, DONE_MIN_ARITY)?;
                SyncMessage::Done
            }
            _ => return Err(ProtoError::BadEntry("unknown sync message")),
        };
        r.finish()?;
        Ok(msg)
    }
}

/// The additive rule's other half: slots past the last one this build knows are a newer
/// sender's, and are stepped over whatever they hold. Each is still a well-formed canonical
/// item (the reader refuses anything else), so garbage cannot hide in the tail.
fn skip_trailing(r: &mut Reader<'_>, arity: u64, known: u64) -> Result<(), ProtoError> {
    for _ in known..arity {
        r.skip_value()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_messages_round_trip() {
        let hello = SyncMessage::Hello {
            root: [7u8; 32],
            frontiers: vec![
                Frontier {
                    author: [7u8; 32],
                    service: 0,
                    instance: None,
                    floor: 0,
                    head: 4,
                    head_hash: [70u8; 32],
                },
                Frontier {
                    author: [8u8; 32],
                    service: 12,
                    instance: Some([5u8; 16]),
                    floor: 0,
                    head: 2,
                    head_hash: [12u8; 32],
                },
                Frontier {
                    author: [8u8; 32],
                    service: 2,
                    instance: None,
                    floor: 3,
                    head: 17,
                    head_hash: [80u8; 32],
                },
            ],
            proof: None,
            wanted: vec![],
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: String::new(),
            crowd: Crowd::default(),
            name: String::new(),
            about: About::default(),
        };
        let proven = SyncMessage::Hello {
            root: [7u8; 32],
            frontiers: vec![],
            proof: Some(MemberProof { leaf: [9u8; 32], sig: [1u8; 64] }),
            wanted: vec![],
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: String::new(),
            crowd: Crowd::default(),
            name: String::new(),
            about: About::default(),
        };
        let scoped = SyncMessage::Hello {
            root: [7u8; 32],
            frontiers: vec![],
            proof: None,
            wanted: vec![0, 2],
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: String::new(),
            crowd: Crowd::default(),
            name: String::new(),
            about: About::default(),
        };
        let entry = SyncMessage::Entry(vec![0x82, 0x41, 0x00, 0x41, 0x00]);
        let done = SyncMessage::Done;

        for msg in [hello, proven, scoped, entry, done] {
            let bytes = msg.encode().unwrap();
            assert_eq!(SyncMessage::decode(&bytes).unwrap(), msg);
        }
    }

    #[test]
    fn the_version_slot_round_trips() {
        let hello = SyncMessage::Hello {
            root: [7u8; 32],
            frontiers: vec![],
            proof: None,
            wanted: vec![],
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: "0.1.4".to_string(),
            crowd: Crowd::default(),
            name: String::new(),
            about: About::default(),
        };
        let bytes = hello.encode().unwrap();
        assert_eq!(SyncMessage::decode(&bytes).unwrap(), hello);
        let long = SyncMessage::Hello {
            root: [7u8; 32],
            frontiers: vec![],
            proof: None,
            wanted: vec![],
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: "x".repeat(MAX_VERSION_LEN + 1),
            crowd: Crowd::default(),
            name: String::new(),
            about: About::default(),
        };
        assert_eq!(long.encode(), Err(ProtoError::BadEntry("version text too long")));
    }

    fn bare_hello(crowd: Crowd) -> SyncMessage {
        SyncMessage::Hello {
            root: [7u8; 32],
            frontiers: vec![],
            proof: None,
            wanted: vec![],
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: "0.2.0".to_string(),
            crowd,
            name: String::new(),
            about: About::default(),
        }
    }

    /// The crowd slot (plans/CROWD.md): a holder's word and a referral both cross, and an
    /// older sender's Hello - arity 9, no slot - reads as holding nothing and referring nobody.
    #[test]
    fn the_crowd_slot_round_trips_and_defaults() {
        for crowd in [
            Crowd::default(),
            Crowd { holds: true, holders: vec![] },
            Crowd { holds: false, holders: vec![[1u8; 32], [2u8; 32]] },
        ] {
            let hello = bare_hello(crowd);
            assert_eq!(SyncMessage::decode(&hello.encode().unwrap()).unwrap(), hello);
        }

        let mut w = Writer::new();
        w.array(9);
        w.uint(TAG_HELLO);
        w.bytes(&[7u8; 32]);
        w.array(0); // frontiers
        w.array(0); // proof
        w.array(0); // wanted
        w.array(2); // depth
        w.uint(0);
        w.uint(0);
        w.array(0); // instances
        w.array(0); // key proofs
        w.text("0.2.0");
        assert_eq!(SyncMessage::decode(&w.into_bytes()).unwrap(), bare_hello(Crowd::default()));
    }

    /// The name slot (plans/NETWORK.md): a machine's name crosses, an older sender's Hello -
    /// arity 10, no slot - reads as nameless, and a page of text is not a name.
    #[test]
    fn the_name_slot_round_trips_defaults_and_is_bounded() {
        let named = |name: &str| {
            let SyncMessage::Hello {
                root,
                frontiers,
                proof,
                wanted,
                ceiling,
                below,
                instances,
                key_proofs,
                version,
                crowd,
                ..
            } = bare_hello(Crowd::default())
            else {
                unreachable!()
            };
            SyncMessage::Hello {
                root,
                frontiers,
                proof,
                wanted,
                ceiling,
                below,
                instances,
                key_proofs,
                version,
                crowd,
                name: name.to_string(),
                about: About::default(),
            }
        };
        let hello = named("curtis's mac mini");
        assert_eq!(SyncMessage::decode(&hello.encode().unwrap()).unwrap(), hello);
        assert_eq!(
            named(&"x".repeat(MAX_NAME_LEN + 1)).encode(),
            Err(ProtoError::BadEntry("name text too long"))
        );

        let mut w = Writer::new();
        w.array(10);
        w.uint(TAG_HELLO);
        w.bytes(&[7u8; 32]);
        w.array(0); // frontiers
        w.array(0); // proof
        w.array(0); // wanted
        w.array(2); // depth
        w.uint(0);
        w.uint(0);
        w.array(0); // instances
        w.array(0); // key proofs
        w.text("0.2.0");
        w.array(2); // crowd
        w.uint(0);
        w.array(0);
        assert_eq!(SyncMessage::decode(&w.into_bytes()).unwrap(), named(""));
    }

    /// The about slot (plans/NETWORK.md): a machine's client, device and counts cross; an older
    /// sender's Hello reads as saying nothing; and a word past its cap is refused both ways.
    #[test]
    fn the_about_slot_round_trips_defaults_and_is_bounded() {
        let with = |about: About| {
            let SyncMessage::Hello {
                root,
                frontiers,
                proof,
                wanted,
                ceiling,
                below,
                instances,
                key_proofs,
                version,
                crowd,
                name,
                ..
            } = bare_hello(Crowd::default())
            else {
                unreachable!()
            };
            SyncMessage::Hello {
                root,
                frontiers,
                proof,
                wanted,
                ceiling,
                below,
                instances,
                key_proofs,
                version,
                crowd,
                name,
                about,
            }
        };
        let hello =
            with(About { client: "hdt".into(), device: "android".into(), users: 3, personas: 7 });
        assert_eq!(SyncMessage::decode(&hello.encode().unwrap()).unwrap(), hello);
        let long = with(About { device: "x".repeat(MAX_DEVICE_LEN + 1), ..Default::default() });
        assert_eq!(long.encode(), Err(ProtoError::BadEntry("about text too long")));

        // An arity-11 Hello: the name, and no about.
        let mut w = Writer::new();
        w.array(11);
        w.uint(TAG_HELLO);
        w.bytes(&[7u8; 32]);
        w.array(0);
        w.array(0);
        w.array(0);
        w.array(2);
        w.uint(0);
        w.uint(0);
        w.array(0);
        w.array(0);
        w.text("0.2.0");
        w.array(2);
        w.uint(0);
        w.array(0);
        w.text("");
        assert_eq!(SyncMessage::decode(&w.into_bytes()).unwrap(), with(About::default()));
    }

    /// The busy referral (plans/CROWD.md, ruling 3): a list per persona, inside its caps, and
    /// a bare or garbled `busy` still reads as busy - only the referral is lost.
    #[test]
    fn a_busy_close_refers_per_persona_within_its_caps() {
        assert_eq!(decode_busy(b"busy"), Some(vec![]), "an older node's busy refers nobody");
        assert_eq!(decode_busy(b"done"), None, "not a busy close at all");
        let refs: Vec<BusyReferral> = vec![
            ([1u8; 32], vec![[10u8; 32], [11u8; 32]]),
            ([2u8; 32], vec![]),
            ([3u8; 32], vec![[30u8; 32]; MAX_BUSY_HOLDERS + 2]),
        ];
        let wire = encode_busy(&refs);
        assert!(wire.starts_with(BUSY));
        let back = decode_busy(&wire).unwrap();
        assert_eq!(back.len(), 2, "a persona with no holders isn't named");
        assert_eq!(back[0], refs[0]);
        assert_eq!(back[1].1.len(), MAX_BUSY_HOLDERS, "holders truncated to the cap");
        let full: Vec<BusyReferral> =
            (0..5u8).map(|i| ([i; 32], vec![[i; 32]; MAX_BUSY_HOLDERS])).collect();
        let wire = encode_busy(&full);
        assert_eq!(decode_busy(&wire).unwrap().len(), MAX_BUSY_PERSONAS);
        assert!(wire.len() < 600, "fits a close frame: {} bytes", wire.len());
        let mut junk = BUSY.to_vec();
        junk.extend([0xff, 0x00]);
        assert_eq!(decode_busy(&junk), Some(vec![]), "garbage refers nobody, still busy");
    }

    /// A referral is a handful, never a directory - refused past the cap on both sides of
    /// the wire, and `holds` is a yes or a no.
    #[test]
    fn the_crowd_slot_is_bounded() {
        let stuffed = bare_hello(Crowd { holds: false, holders: vec![[3u8; 32]; MAX_HOLDERS + 1] });
        assert_eq!(stuffed.encode(), Err(ProtoError::BadEntry("too many holders")));

        let tail = |holds: u64, holders: usize| {
            let mut w = Writer::new();
            w.array(10);
            w.uint(TAG_HELLO);
            w.bytes(&[7u8; 32]);
            w.array(0);
            w.array(0);
            w.array(0);
            w.array(2);
            w.uint(0);
            w.uint(0);
            w.array(0);
            w.array(0);
            w.text("");
            w.array(2);
            w.uint(holds);
            w.array(holders as u64);
            for _ in 0..holders {
                w.bytes(&[3u8; 32]);
            }
            SyncMessage::decode(&w.into_bytes())
        };
        assert!(tail(1, MAX_HOLDERS).is_ok());
        assert_eq!(tail(0, MAX_HOLDERS + 1), Err(ProtoError::BadEntry("too many holders")));
        assert_eq!(tail(2, 0), Err(ProtoError::BadEntry("holds is 0 or 1")));
    }

    /// The pre-scoping Hello (arity 4, no wanted slot) still decodes - as unscoped, which
    /// is exactly what it always meant: every later slot reads as its default.
    #[test]
    fn an_arity_four_hello_decodes_as_unscoped() {
        let mut w = Writer::new();
        w.array(4);
        w.uint(0); // TAG_HELLO
        w.bytes(&[7u8; 32]);
        w.array(0); // no frontiers
        w.array(0); // anonymous
        let msg = SyncMessage::decode(&w.into_bytes()).unwrap();
        assert_eq!(
            msg,
            SyncMessage::Hello {
                root: [7u8; 32],
                frontiers: vec![],
                proof: None,
                wanted: vec![],
                ceiling: 0,
                below: 0,
                instances: vec![],
                key_proofs: Vec::new(),
                version: String::new(),
                crowd: Crowd::default(),
                name: String::new(),
                about: About::default(),
            }
        );
    }

    #[test]
    fn a_stuffed_wanted_list_is_rejected() {
        let msg = SyncMessage::Hello {
            root: [7u8; 32],
            frontiers: vec![],
            proof: None,
            wanted: (0..(MAX_WANTED_SERVICES as u32 + 1)).collect(),
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: String::new(),
            crowd: Crowd::default(),
            name: String::new(),
            about: About::default(),
        };
        assert_eq!(msg.encode(), Err(ProtoError::BadEntry("too many wanted services")));
    }

    #[test]
    fn unknown_tags_and_short_frames_are_rejected() {
        // Tag 9 doesn't exist.
        let mut w = Writer::new();
        w.array(1);
        w.uint(9);
        assert_eq!(
            SyncMessage::decode(&w.into_bytes()),
            Err(ProtoError::BadEntry("unknown sync message"))
        );
        // A Hello missing a slot its first release required is not a Hello.
        let mut w = Writer::new();
        w.array(3);
        w.uint(TAG_HELLO);
        w.bytes(&[7u8; 32]);
        w.array(0);
        assert_eq!(
            SyncMessage::decode(&w.into_bytes()),
            Err(ProtoError::BadEntry("unknown sync message"))
        );
        // An Entry with no bytes slot.
        let mut w = Writer::new();
        w.array(1);
        w.uint(TAG_ENTRY);
        assert!(SyncMessage::decode(&w.into_bytes()).is_err());
    }

    /// The additive rule, from the older reader's side: a frame from a build that appended
    /// slots this one has never heard of decodes to what this one knows, and the tail's shape
    /// is not its business - a text, a nested array, a map, a huge integer, all skipped.
    #[test]
    fn slots_past_the_ones_we_know_are_skipped() {
        let mut w = Writer::new();
        w.array(HELLO_ARITY + 4);
        w.uint(TAG_HELLO);
        w.bytes(&[7u8; 32]);
        w.array(0); // frontiers
        w.array(0); // proof
        w.array(0); // wanted
        w.array(2); // depth
        w.uint(0);
        w.uint(0);
        w.array(0); // instances
        w.array(0); // key proofs
        w.text("9.9.9"); // version
        w.array(2); // crowd
        w.uint(0);
        w.array(0);
        w.text("a machine"); // name
        w.array(4); // about
        w.text("hdt");
        w.text("mac");
        w.uint(1);
        w.uint(2);
        w.text("a future slot"); // and four this build cannot name
        w.array(2);
        w.uint(1);
        w.uint(2);
        w.map(1);
        w.uint(3);
        w.bytes(&[1, 2, 3]);
        w.uint(u64::MAX);
        let msg = SyncMessage::decode(&w.into_bytes()).unwrap();
        let SyncMessage::Hello { version, wanted, name, about, .. } = msg else {
            panic!("a Hello");
        };
        assert_eq!(version, "9.9.9");
        assert_eq!(name, "a machine");
        assert_eq!(about.device, "mac");
        assert!(wanted.is_empty());

        // The same for the two frames that have never grown, so that they can.
        let mut w = Writer::new();
        w.array(3);
        w.uint(TAG_DONE);
        w.text("later");
        w.uint(7);
        assert_eq!(SyncMessage::decode(&w.into_bytes()).unwrap(), SyncMessage::Done);
        let mut w = Writer::new();
        w.array(3);
        w.uint(TAG_ENTRY);
        w.bytes(&[0x82, 0x41, 0x00, 0x41, 0x00]);
        w.array(0);
        assert_eq!(
            SyncMessage::decode(&w.into_bytes()).unwrap(),
            SyncMessage::Entry(vec![0x82, 0x41, 0x00, 0x41, 0x00])
        );

        // A truncated tail is still a malformed frame: skipping reads real items only.
        let mut w = Writer::new();
        w.array(HELLO_ARITY + 1);
        w.uint(TAG_HELLO);
        w.bytes(&[7u8; 32]);
        w.array(0);
        w.array(0);
        w.array(0);
        w.array(2);
        w.uint(0);
        w.uint(0);
        w.array(0);
        w.array(0);
        w.text("0.2.0");
        // ...and nothing where the tenth slot should be.
        assert!(SyncMessage::decode(&w.into_bytes()).is_err());
    }

    #[test]
    fn inverted_frontiers_are_rejected_both_ways() {
        let bad = SyncMessage::Hello {
            root: [1u8; 32],
            frontiers: vec![Frontier {
                author: [1u8; 32],
                service: 0,
                instance: None,
                floor: 5,
                head: 2,
                head_hash: [0u8; 32],
            }],
            proof: None,
            wanted: vec![],
            ceiling: 0,
            below: 0,
            instances: vec![],
            key_proofs: Vec::new(),
            version: String::new(),
            crowd: Crowd::default(),
            name: String::new(),
            about: About::default(),
        };
        assert!(bad.encode().is_err());

        // Hand-encode the same inversion and confirm the reader refuses it too.
        let mut w = Writer::new();
        w.array(4);
        w.uint(TAG_HELLO);
        w.bytes(&[1u8; 32]);
        w.array(1);
        w.array(5);
        w.bytes(&[1u8; 32]);
        w.uint(0);
        w.uint(5);
        w.uint(2);
        w.bytes(&[0u8; 32]);
        w.array(0); // empty proof slot
        assert_eq!(
            SyncMessage::decode(&w.into_bytes()),
            Err(ProtoError::BadEntry("frontier floor above head"))
        );
    }

    #[test]
    fn member_proofs_are_channel_bound() {
        let leaf = ed25519_dalek::SigningKey::from_bytes(&[4u8; 32]);
        let (root, us, them) = ([1u8; 32], [2u8; 32], [3u8; 32]);

        let proof = MemberProof::create(&root, &us, &them, &leaf);
        proof.verify(&root, &us, &them).unwrap();

        // Any element of the binding changing kills the proof: different connection endpoints,
        // different identity, or swapped roles.
        assert!(proof.verify(&root, &us, &[9u8; 32]).is_err());
        assert!(proof.verify(&[9u8; 32], &us, &them).is_err());
        assert!(proof.verify(&root, &them, &us).is_err());
    }

    #[test]
    fn oversized_entries_are_rejected() {
        let too_big = SyncMessage::Entry(vec![0; MAX_ENTRY_BYTES + 1]);
        assert!(too_big.encode().is_err());
    }
}
