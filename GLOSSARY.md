# Glossary

The project's vocabulary, grouped by layer. Terms marked _(planned)_ exist in
PROJECT_PLAN but not yet in code. The second section is the Cozyweb language
mapping — which of these words users are ever allowed to meet, and in what
costume.

## Names

- **Ringtome** — the protocol, and the reference node that speaks it
  (`ringtome`, `ringtome-proto`). Chains, identities, sync, the trust web. What
  another implementation would implement.
- **Horse Drawing Tycoon 2** — the consumer application built on Ringtome: the
  desktop app and the UI, at horsedrawingtycoon.com. What a person installs and
  opens. (2026-09-25; see PROJECT_PLAN's _Two names_.)
- **Server / Device** — what a person calls the node when they administer it:
  its settings are **server settings** in a browser and **device settings** in
  the desktop app, the last section of hrseSettings
  (`node/js/serversettings.js`; an app of their own, hrseServer / hrseDevice,
  until 2026-11-11). "Node" is the protocol's word and stays off those screens.
  (2026-09-25)

## Identity

- **identity** — a person(a). Cryptographically: a tree of ed25519 keypairs. The
  root's public key _is_ the identity's global name, forever.
- **root key** — the keypair whose pubkey names the identity. May go cold,
  retire, or die without ending the identity.
- **key tree** — all of an identity's keys, related by signed authorizations,
  totally ordered by seniority. Computed locally from chain entries by any
  relying party (`proto::keytree`).
- **leaf key** — a key held by one node to act as the identity there. A node
  holds only its own leaf, never the root or another node's leaf.
- **recovery key** — a keypair minted at identity creation as the root's _first_
  child, handed to the user (the photo ceremony) and never persisted by the
  node. Structurally senior to every later key; the break-glass credential and
  the only reset-eligible key.
- **rank path** — a key's position as the vector of birth indices from the root
  (root `[]`, first child `[0]`, its second child `[0,1]`). Lexicographic
  comparison of rank paths _is_ the authority order.
- **seniority** — the entire authority relation: any senior key may revoke any
  junior one. Determined by rank path; birth order, never wall-clock time.
- **usurper list / stamp** — the cumulative list of already-senior keys a parent
  signs into each child's authorization. The child's portable,
  self-incriminating credential; validators recompute it from the parent's chain
  and reject mismatches.
- **authorize** — the statement admitting a new key to the tree (entry type 1).
- **revoke** — the statement ejecting a key (entry type 2), with a
  **disposition**:
  - **retirement** — "closed, no prejudice": anchored history honored, children
    live. Self-issuable.
  - **repudiation** — "hostile, quarantine": everything beyond the anchors
    distrusted, the subtree dies. Strictly-senior-issuable only.
- **anchor** — a `(service, seq, head_hash)` triple in a revocation, pinning the
  exact prefix of the revoked key's chain that remains trusted. The hash is what
  makes backdating impossible.
- **ceiling** — the per-chain consequence of anchors: entries at or below it
  stand; beyond it, refused.
- **equivocation / fork** — one key signing two different entries at the same
  sequence number. The only way un-orderable siblings arise; indistinguishable
  between malice and a stale-backup restore; resolved by the **tiebreaker**
  (lowest child pubkey) for convergence, not fairness. A fork condemns the key.

## The log (IM-AOL)

- **IM-AOL** — Identity-Managed Append-Only Log: the data structure under
  everything. Per-key, per-service signed hash chains.
- **entry** — the atomic unit of signed history. On the wire: an **envelope**
  `[body, sig]`; the signature covers `domain-tag || body-bytes`, so
  verification slices and never re-encodes.
- **chain** — one key's entries for one **service** (identity-public = 0,
  profile-public = 2, documents-private = 6, …), dense sequence numbers
  (**seq**), each entry's **prev_hash** pinning its predecessor's exact bytes.
- **entry hash** — BLAKE3-256 of the envelope bytes; the entry's name; what
  chains link and anchors pin.
- **payload** — an entry's type-specific body: **inline** (small, canonical
  CBOR) or a **blob** reference (32-byte hash of droppable external content —
  delete = drop the blob, the signed header survives).
- **canonical CBOR** — the deterministic byte encoding (shortest-form, sorted
  keys, NFC text). One logical value, exactly one accepted byte encoding; strict
  readers reject everything else.
- **type registry** — the append-only namespace of service ids and entry-type
  ids (`proto::registry`).
- **materialized view** — a query-shaped projection of the log (e.g.
  `profile_view`, the document/annotation tables). Persisted in the encrypted
  local database (since 2026-07-20) but **disposable by design**; **rebuild**
  wipes views and replays the log, re-validating every link. Views hold facts;
  judgment (DAG resolution, merge rungs) stays in code.
- **live cache** — the browser's materialized view, one hop further out: a
  Dexie/IndexedDB mirror of the node's view rows (profile, doc summaries,
  taxonomy roster), fed by a per-identity read-only WebSocket stream —
  whole-kind refreshes keyed by a frontier- fingerprint cursor: matching cursor
  → live, any doubt → full snapshot. Writes never ride the socket (HTTP POST in,
  websocket out); the browser holds no keys, is never a device, and the cache is
  disposable — drop and re-stream; dropped unconditionally on logout. The
  optimistic **shadow overlay** _(planned)_ arrives with the notes editor, its
  first writer (PROJECT_PLAN, The Browser Is a View).
- **journal** — the flat per-identity file (`journals/<root>.jnl`) of raw
  accepted entries, appended verbatim at ingest as plaintext length-prefixed
  frames — deliberately unencrypted, because entries are already signed
  immutable envelopes (private payloads already ciphertext) and a recovery
  artifact must be readable with zero key material. Written ahead of the
  database insert (journal ⊇ database, always); makes every database fully
  derived state — rebuild = replay through the sync gate — including for
  single-device identities; the insurance that lets a beta database engine sit
  under the views.

## Files & documents

- **file** — content-addressed bytes in the node's blob store (iroh-blobs,
  BLAKE3): **immutable and nameless by construction**, because the hash _is_ the
  identity — "editing" a file can only mint a different file. Not the thing a
  user edits (that's a **document**); a file is one frozen body. **Private**
  files are epoch-encrypted with a random nonce and addressed by _ciphertext_
  hash; **public** files are plaintext, addressed by plaintext hash (dedup
  returns exactly where it's safe). The store is content-agnostic and **global
  per node** — files are identity-agnostic; the per-identity ledger is SQLite's
  job (`node/src/files.rs`).
- **file hash** — a file's BLAKE3 name. For private files it is unforgeable and
  unlinkable: it depends on the secret epoch key _and_ a random per-file nonce,
  so nobody — member or not — can precompute a target's hash or reverse one to
  known content. Why serving needs no gate.
- **document** — a stable identity whose versions form a DAG, bodies in the file
  layer. Format-agnostic: a note is a document with a text body; the same
  machinery versions anything with rolling states. **A document is a history of
  files wearing a name**: each version points at the file that is its frozen
  body; every edit mints a new file and repoints. What the OS colloquially calls
  "a file" (the mutable, named, editable thing) is our _document_; our _file_ is
  invisible plumbing beneath it. Documenthood is opt-in — an image baked into a
  note body is a file with no document (no id, no history); the same image
  _versioned in its own right_ is a document.
- **doc_id** — a document's stable identity across all its versions; what
  taxonomies and publication reference — never version hashes, or every edit
  would shatter every reference.
- **version** — one save: a small CBOR **header**
  `{doc_id, parents, file_hash, title, format?, refs?}` appended to a chain. A
  version's identity is its entry hash. Whole-file snapshot, never a diff.
- **parents** — the DAG edges: entry hashes this version was edited from. A list
  from day one (git's model): zero at genesis, one for a save, two-plus for a
  merge. Two saves sharing a parent are **divergence**; keep-both is the
  universal resolution, auto-merge a per-format capability.
- **format** — which closed-enum interpretation the body bytes get (plaintext,
  Marquee, …). Never a free MIME string: the declared type is enforced, never
  trusted.
- **refs** — a _derived_ index of the doc ids a version's body references,
  carried in its header (key 11, since 2026-08-14) so GC and backlinks never
  decrypt every body. The body stays the source of truth.
- **pin** — retention machinery: `(root, blob hash)`, protecting one blob from
  GC on behalf of one identity. An identity's pin set always equals the live set
  computed from its views — reconciled idempotently, rebuildable,
  prefix-droppable. The IPFS sense of the word; implemented atop iroh-blobs'
  "tags," but **never called a tag here**, because:
- **notebook / bucket** — a named collection a document belongs to: "notebook"
  on screen, "bucket" in the engine room (`?bucket=` in an address).
- **twin** — the public copy of a private media document, minted when a post
  that embeds it is published (`record/bake.rs`); the original stays private.
- **rebroadcast** — a signed pointer at someone else's document: a share, on its
  own public chain (service 10).
- **takedown** — an author retracting a published post: a signed retraction on
  their own chain, final for that doc id (republishing mints a new one).
- **tag** — a user's plural, plain-string organizing labels on documents
  (annotation layer: LWW set-elements grouped per-document on the doc-meta
  chain, external to what they organize; merge unit is the single `(doc, tag)`
  pair). Tags organize; pins retain. The two never meet.
- **annotation** — a private human assertion about one document (`description`,
  `artist`, `album`, `source`, …): a key→value LWW register in the doc's
  collection (`annot:<root>/<doc_id>`) on the doc-meta chain. The placement
  test's third category: measured facts ride the version header, ordered
  curation is a taxonomy, per-doc assertions are annotations.
- **taxonomy** — user-defined ordered structure over documents (reading lists,
  albums, knowledge-base trees): a `tax:<taxonomy_id>` collection on the
  doc-meta chain whose set elements are `(root, doc_id)` references carrying
  rank values (fractional base-36 strings, `record/rank.rs`), order assembled at
  read time — rank ascending, element tiebreak. Existence is a roster fact
  (`taxonomies` set), so an empty list exists and deletion is one remove; titles
  are ordinary annotations on the taxonomy's own id. External to what it
  organizes, always. Trees are **composition**: a taxonomy placed as a member of
  another IS the tree — interior nodes are titled sub-lists, multi-parent is
  allowed (a DAG), and a cycle never corrupts storage: `place` refuses the
  locally-visible one, and the tree read's visited set renders any merge-created
  loop (or a diamond's second visit) as a titled stub-link. Published form
  _(planned)_: a taxonomy _document_ — the tree folded into an
  ordered-references body at the membrane crossing (PROJECT_PLAN, Taxonomies).
- **doc-meta chain** — the private chain (service 7) carrying annotations, tags,
  and taxonomies: every private fact _about_ documents. Its own chain,
  pre-graduated off `general-private`, because annotation volume scales with
  library size and `service` is the only cleartext partition key on an encrypted
  chain.

## The network

- **node** — a Rust server running this protocol, agenting identities for its
  users. Distinct from a key: a node _holds_ keys.
- **endpoint** — the node's iroh transport identity (its own keypair — never an
  identity key; signature domains keep the roles apart).
- **sync** — the custom replication protocol over iroh QUIC: a **symmetric
  exchange** of Hello (frontiers) and entries, both directions, identity chains
  first.
- **frontier** — a per-chain held range `[floor..head]`. A range, not a
  high-water mark, so chains can someday be held shallow (git-shallow-clone
  style) without a protocol break.
- **validation gate** — the checks every arriving entry passes _before storage_:
  strict decode, signature, chain contiguity, tree membership, ceilings. Sync is
  the trust boundary.
- **adoption** — the add-a-node ceremony: the joining node mints a leaf and
  emits a **request code**; the root's node authorizes it and emits a **grant
  code**; the joining node syncs, finds its authorization on-chain, and starts
  agenting.
- **agenting** — holding a leaf key and acting for an identity (writing,
  signing). Contrast:
- **fronting** _(planned)_ — serving an identity's public data without holding
  any key. Serving requires no authority; authoring does.
- **serving record** — a small signed statement published under a leaf key:
  "this leaf serves root R at endpoint E." A pointer, never an authority — trust
  always comes from chain-to-root verification at sync time.
- **endpoint record** — endpoint id → socket addresses; transport plumbing
  (iroh's own discovery in mainline mode, simulated by the local stub
  otherwise).
- **directory** — where records are published/resolved: `off`, `local:<path>`
  (the shared-folder DHT stand-in), or `mainline` (the real BitTorrent DHT via
  pkarr).
- **publication is an act** — the doctrine that nothing about an identity
  reaches public infrastructure as a side effect; serving records exist only
  after an explicit "serve" step, because a DHT publish is an irrevocable,
  scrapeable disclosure.
- **monotonic memory** — a relying party never un-learns: the highest-authority
  statement seen is remembered forever, so eclipse can delay truth but not roll
  it back. (Implicit in the append-only store today; becomes an explicit
  component for remote identities.)
- **the three lanes** — how visible a chain's content is, always a property of
  the _service slot_ and never a flag on an entry (**Copy, Don't Flip**):
  **sealed** (epoch-key ciphertext — your private chains, and the two-party DM),
  **member-gated** (plaintext, served only to a peer presenting a member proof —
  a group's member lane), and **public** (served to whoever asks). Crossing
  between them is a re-sign, never a toggle.
- **shelf** — a persona's public posts, newest first, as anyone reads them.
- **peek** — a look at a persona nobody on this node follows: their public lanes
  fetched without a subscription, kept while someone looks and let go after
  (PROJECT_PLAN, Peeks).
- **fragment** — one shared document, fetched on its own from the node that
  shared it, without syncing its author (proto `fragment`).
- **memo** — a `node.db` table keeping what the per-persona databases say, so a
  question asked across personas never opens each one (`persona_frontiers`, the
  feed journal).
- **member proof** — a leaf signature over (root, its endpoint, our endpoint),
  channel-bound to the iroh connection, verified against the local key tree.
  What gates the sealed and member-gated lanes; unproven peers get neither
  entries nor frontiers, so cadence stays private.
- **roster** — a group's membership: who is in, who owns it and what it is
  called, folded from every member's own lanes (proto `roster`,
  plans/GROUPS.md). Nobody writes anyone else's record, so the same entries fold
  to the same roster on every node, in whatever order they arrived.
- **owner tree** — a group's owners, ranked like a key tree: the founder is the
  root owner, each later owner is appointed by an existing one, and any two
  compare at their lowest common ancestor (plans/GROUPS.md, section 4).

## Trust and contacts

- **vouch** _(planned)_ — "I met this human": the scarce, in-person-verified
  edge everything Sybil-resistant is built on. A follow is _never_ a vouch.
  (Groups have a narrower vouch, built: a member's word that lets a persona
  through a group's door - plans/GROUPS.md, section 13.)
- **trust / credibility / interest / taste** _(planned)_ — the four scores;
  trust underlies the rest and is computed as joint network flow over vouch
  edges within a bounded horizon. What is built is the per-contact **dial**.
- **dial** — your setting for one contact: trust, interest and rebroadcasts,
  each a band (`low`, `medium`, …), kept on your own contact register and
  published as an edge unless you withhold it.
- **unlock** — something bought with HorseBucks that opens an app or a feature
  for a persona (hrseBank's Market): a fact on its private chain, so every
  computer of the persona owns it. A tutorial, not a lock - the node serves
  every feature to anyone who asks (plans/UNLOCKS.md).
- **contact name** — your private, never-synced-outside-your-identity label for
  someone; binds to the root, not the display name, which is what defeats
  costume attacks.
- **display name** — an identity's mutable self-claim. **identicon** — the
  unforgeable visual derived from the root pubkey that disambiguates it.
- **device name** — your private label for your own keys ("macbook-curtis", not
  `dd7ee7d7…`): the `devices` register collection on general-private, synced to
  your own nodes only. Keys are born labeled with their node's configured name
  (`RINGTOME_NODE_NAME`, default hostname); the recovery key is a role, rendered
  by rank, never labeled. Collisions disambiguate with a derived pubkey
  shortcode, UI-side. Never authority: ceremonies target pubkeys, always.

## Cozyweb language mapping

The UI teaches at most two or three concepts, each in domestic clothing.
Everything in the left column is **banned from the UI permanently**
(PROJECT_PLAN, The Cozyweb Surface).

| engine room                                               | the UI says                                                                                                                                                                                                                                                                        |
| --------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| identity / key tree                                       | you; your **persona**(s) — the single taught concept                                                                                                                                                                                                                               |
| account (node login)                                      | _(never a noun — "sign in", "new here?"; once a persona is open, the bar shows the persona and the username recedes)_                                                                                                                                                              |
| divergence / diverged heads                               | a **conflict** (red chip) when edits genuinely overlap; just "merged" (green) when the read-time weave is clean; "two versions" in listings                                                                                                                                        |
| recovery key + photo ceremony                             | your **spare key** — "take a picture, keep it safe"                                                                                                                                                                                                                                |
| adoption (request/grant codes)                            | "**invite this computer to be you**" (QR handshake)                                                                                                                                                                                                                                |
| vouch                                                     | "**I know this person for real**"                                                                                                                                                                                                                                                  |
| node / agenting                                           | your computers / your places                                                                                                                                                                                                                                                       |
| serve + publish record                                    | **share** (sharing is what makes you findable)                                                                                                                                                                                                                                     |
| sync, chain, entry, seq, hash                             | _(invisible — no costume; they simply never surface)_                                                                                                                                                                                                                              |
| repudiate                                                 | "**lock out** this computer" — the forceful door: its invitees are shut out with it, and the one question that decides the record is "was this computer you?" ("it was me until now" = anchored cut / "it was never me" = genesis cut). Status chip: "locked out"                  |
| retire                                                    | "**have this computer leave**" — the voluntary door, gentle on purpose (everything it wrote stays good, invitees stay); on your own computer, "**leave this persona**". Status chip: "left". The two doors deliberately differ in _agency_, not just severity (settled 2026-07-30) |
| standing / detach (a node discovering its own revocation) | the **farewell** (2026-07-31): "This computer has been locked out." / "This computer has left the persona." — a plain goodbye, one button ("okay - let it go"), and the node returns to "nobody lives here". Never a read-only ghost town                                          |
| the `notes` app                                           | **hrseWriter**                                                                                                                                                                                                                                                                     |
| the `lost-found` app                                      | **hrseFiles**                                                                                                                                                                                                                                                                      |
| the `people` app                                          | **hrseNeighbors**                                                                                                                                                                                                                                                                  |
| the `notifications` app                                   | **hrseNags**                                                                                                                                                                                                                                                                       |
| pubkey                                                    | _(never text; rendered as the identicon)_                                                                                                                                                                                                                                          |
