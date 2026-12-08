# Ringtome — Next Steps

Here's where we write out _things we're planning to work on_.

This is a loose plan of upcoming feature work and immediate near-term goals we
are driving towards.

**Forward-looking only:** finished work leaves this file - full report in
[HISTORY.md](HISTORY.md).

## Near-Term Goals

### Demo Output

- the big-search crawl's residuals (HISTORY 2026-10-02 has what was found and
  cut):
  - the server's fold costs a median 851 ms with nothing else in flight; a
    laptop does a comparable persona in ~50 ms. Which leg, and is it the box
    (disk fsync? cores?) or the data (node.db's size)? A fresh 30 minutes of log
    after this deploy says whether the crawl is gone
  - one connection per persona: every read queues behind every write and fold
    statement, in arrival order. A read-only second connection would stop that -
    but the 2026-08 stale-read dig named cross-connection WAL visibility as a
    suspect, so it wants its own design
  - a turso statement runs inside one poll and holds its tokio worker while it
    runs: a heavy read can stall the runtime on a small box. Worth checking the
    server's core count; `spawn_blocking` for the heavy readers if it's low
- check if HorseBucks are actually using a bigint
- when I tag stuff in my personal feed (which is huge) it doesn't update right
  away
- feed/user search result highlighting
- An article on Managing Operator Liability
- Probably a bad idea: An open demo server (free registration, but it deletes
  all of its users after N days ) (why not: we still are responsible for what we
  host for that 7 days)
- stacked updates (3 updates are available...)

### Launch to Website

- Logging & graphs
- Migrate yer content
- report flow (and full-node blocks?)
- apparently the Posts page only deals with the last 5000 things, and we might
  need to deal with that the same way we dealt with Feeds... eventually.
- the Posts page can lose it's place while the Feeds page can't?
- a library of fun templates

### Actual Horse Drawing & Tycooning

- Multiplayer Drawing App (use chat as the heart)

### AI agents (MCP)

- Connect real assistants (claude.ai, ChatGPT, Claude Code) to a public node
  running the MCP build: nothing but the suite and hand-driven clients has
  spoken to it yet (plans/MCP.md).
- OAuth (oauth.rs): self-registered clients are capped at 5,000 a node but never
  pruned - forget ones that never connected after a while.

### Chat

- Opus took a crack at fixing chat search losing visible context, but wasn't
  smart enough; revisit with Fable
- **A room on a peeked author 404s** (found by `just test-data` 8 x 120,
  2026-10-18). A persona on node A knocks on a room by an author A holds only as
  a peek. A's copy of the author stops before the room. Visiting the author's
  profile again refreshes nothing
  (`fetched foreign identity ... received=0 peek=true`, with 20 newer posts on
  the author's node). The room door (`room_admits`, `chat::room_head`) reads
  only what's held, so it answers "can't find that room" for good. The reply
  door has the answer for the same case: on a peek, `fragments::fetch_post` by
  id, then read again. Also worth asking: is a peek that never refreshes on a
  revisit intended?

### One publish (plans/ONE_PUBLISH.md)

- **A book page with a future date mints at once under it**: books have no
  schedule, and no ruling says what a dated page should do. Wants one.
- **A group post can't carry a picture from the web or another's post**: the
  public road downloads those into public twins; a group's would want a
  members-only download landing as its media document.

### Groups (plans/GROUPS.md)

- **The ban form wants a look in a browser** (built 2026-12-05, section 13's
  _Banning a branch_): keep or hide, "also ban everyone who came in through
  them", and the people listed to untick, in the modal a member's "ban" opens
  (moved there from under the row, 2026-12-07). A long branch should scroll
  inside the modal with the buttons still in reach.

- **Trust joining wants a look in a browser** (built 2026-12-07,
  plans/GROUPS.md, _Open to people members trust_): the "who can join" choice in
  a public group's editor, and "ask to join" on its public page, with each of
  its three answers (asked, nobody trusts you yet, and an error such as a ban).

- **A group's "new post" may not preselect the group** (seen 2026-10-18 in a
  jsdom drive, on the code before plans/ONE_PUBLISH.md slice 2 as well as
  after): `/ringtome/feed?group=<id>` runs its hand-off (the query is dropped,
  the group's filter applied) but the composer's picker reads "everyone", so the
  post goes public. Check in a browser; `?as_group=` shares the pattern.

- From books in groups (plans/GROUPS.md, section 11b, built 2026-10-18):
  - **The book reader in a group wants a look in a browser**, and so does the
    Publish column's "publish to".
  - **No update post** for a group's book's later rollouts, as a public book
    has.
  - **A group book's own labels** (its title page's tags and description) aren't
    restated on the book as a public book's are; its pages carry their own.
  - **One place per notebook**: moving a published book to another place means
    taking it down first.
- From public groups (plans/PUBLIC_GROUPS.md, built 2026-10-17):
  - **The UI wants a look in a browser**: founding's choice, the open page at
    `/ringtome/groups/{group}`, the follow button, "(Cheese Group)" on cards,
    "in public, as a group" in the picker, the groups on a persona's card.

- From ONE_FEED (built 2026-10-16):
  - **`cascade.cjs`'s "a share held only by a sibling reaches the waking node"
    setup failed once** in a full run on 2026-10-16 ("the sibling learned the
    rebroadcast-follow from the synced ledger") and passed three of three alone.
    A flake to chase.
  - **`onward.cjs`'s "the key comes early: once the share is in cal's feed his
    node asks bea's for it"** failed once in a full run on 2026-10-16, 0 of 5
    reruns. Key-prefetch timing across nodes; another flake to chase.
- From group rooms (plans/GROUP_ROOMS.md, built 2026-10-16):
  - **A removed member still hears a room's bells**, and its presence and
    typing: the topic is one they knew. Never a word. A topic that moves on a
    removal would end it.
  - **A removed member can backdate a line** to before their removal, and it
    stands; the owners' mute is the answer today.
  - **The UI wants a look in a browser**: the chats column's group sections, the
    new-chat form's picker, the group page's chats line.
- From the group page on the feed's cards:
  - **The page lists everything at once.** The feed narrowed to a group answers
    up to `RESULTS_CAP` posts unpaged, as any narrowed feed does; a busy group
    wants the time-ordered feed's cursor.
- From 4c (writing):
  - **Writer's bar shows only if you've unlocked publishing or are in a group**
    (`editor.js` `hasPublishBar` still asks for the unlock): someone in a group
    without the unlock gets no bar to post there from Writer; the feed's
    composer works.
- From 4b (the feed):
  - **Editing a group post from its card wants a look in a browser**: the chip
    and the in-place editor are the public card's, untried on a group's.
- From the app's first part:
  - **Two invites from one person collapse in the bell.** The inbox keeps one
    row per (sender, kind), as it does for mentions, so a second group's invite
    from the same owner replaces the first, both in the bell and in the Groups
    tab's unopened invites. The outbox has the same key, so an undelivered first
    invite is replaced too.
  - **The UI wants a look in a browser.** It passed the gates and the routes
    under it are covered, but nobody has seen it drawn yet.
- From slice 2:
  - **A copied picture's credit in a group.** Someone else's picture copied into
    a group post is carried, but the post doesn't name whose it was, as the
    public road's provenance does.
  - **Shares into a group want a look in a browser.** The "rebroadcast to:"
    window passed the gates, but nobody has seen it drawn yet.
  - **An owner can't hide a share.** A hide names a group post's first version,
    and a share isn't one; a share stays until its sharer takes it back or
    leaves.
  - **A public group's shares are its members' alone.** They ride the
    members-only lane, so the group's public page and its followers never see
    them. Whether they should is Curtis's call.
- From 1b:
  - **A send-side door.** A node dialing for a group sends its lanes to whatever
    node it dialed, unchecked.
  - **The Network page wants a look in a browser**, the server settings (in
    hrseSettings) opened to everyone with it.

### Notifications

- Change the favicon when stuff happens
- the bell's first-heard register (`notifications_first_seen`, routes.rs
  `persona_stamp`) is LWW, so two computers that both hear a piece of news
  before either's word crosses can leave the LATER stamp standing; and the
  register only grows, one key per piece of news, read whole on every bell read.
  Neither bites at today's sizes - keying by computer (min over keys) and
  forgetting keys for rows the memo no longer holds are the fixes if one does.

### Localization

- An in-ui way to cheat your presented language, for testing
- just fully do french and spanish or something
- humanize the writing

### Private Notes

- Export/import's residuals (plans/EXPORT.md, Not yet): an export's `.md` links
  between notes still point at the app's addresses rather than the zip's own
  paths; the APK's webview has no download handler, so an export can't leave a
  phone yet; and an import is held to the node's upload cap (1 GiB on the
  desktop app), less than a persona with years of pictures.
- Document history: let me go back in time
- GC: clean up unused docs and files (first customer: blank drafts - untitled,
  empty, unposted - which the feed stack now hides rather than lists,
  2026-08-28)
- Document: list attached files (informs GC)
  - Produce a list of media files that aren't linked anywhere
- mp3 tags -> annotations (keep things like album artist)
- Find the write-to-echo lag on a big persona: a new note or a publish took
  seconds to reach the mirror on Curtis's node, where a 300-note scratch persona
  echoes in ~30 ms and a 750-doc list builds in ~90 ms. Time each leg on the
  real node - the write, the stream's wake (`gather`), the frame's size, the
  browser's `apply` - before guessing.
- Optimistic rows (js/pure/optimistic.js) for the writes still waiting on the
  stream: a new notebook (buckets.js), emptying a notebook, and the post-side
  surfaces outside the publish bar.

### Public posts and fan-out

- Better organization in Files
- Edit-orphaned twins: a re-bake mints a fresh media twin and the old one stays
  public on the author's own shelf (fragment holders reconcile theirs). Found
  2026-09-05 beside the takedown fix (`retract_post` entombs a buried post's
  twins); the edit door should retire the twins its new refs no longer name,
  with the same "nothing else names it" check.
- External video in public posts? (private works, but linked-external?)
- Envelope-kept reply evidence has no deletion road: a stranger's reply noted
  from its COMMENT envelope outlives its deletion on the parent-author's node
  (and in their reply count) until that node ever meets the replier's chain or
  fragment. Surfaced 2026-08-27 by the count acceptance; candidates: revalidate
  evidence on the fragment ALPN like a fragment, or age it on the door's own
  beat.
- A sealed label rides the chain only (2026-09-10): the fragment road's proofs
  never carry one, so a reader who learns a sealed post by fragment holds its
  labels only once the annotator's chain reaches them. Fine while chains sync;
  revisit if fragments become the main road for sealed posts.
- Save to bucket
- Rate limits on the anonymous doors (PROJECT_PLAN's The node's public face,
  residuals): the front page is the first thing a scraper finds; a per-address
  budget beyond the paging.
- Node-observed feed ("here's everything public that anybody is looking at")
- more granular or time-limited blocks? ("block for 6 months")

### Node Management & Federation

- **Starter contacts, the operator's own** (Curtis, 2026-09-28): every persona
  created on a node begins knowing the official Horse Drawing Tycoon 2 persona,
  Cube Drone and Tom (starters.rs, built). Later: the node operator edits that
  list in their settings, rather than an environment variable.
- use the spare key to build a new identity, create a new spare key
- currently spare key account recovery reveals a hugely important secret to
  potentially a low-level node: bad!
- declare a "management persona"
- storage management
- **Backups store every blob again** (Curtis, 2026-10-13): each backup archives
  the whole blob store, and audio and pictures don't compress, so keeping the
  recent backups the supervisor keeps leaves the server room for about a seventh
  of its media. Blobs are content-addressed and never change: share them between
  backups (hard links, or one blob copy the archives point into) rather than
  copying each into every archive.
- reporting flow
- full-node blocks ("do not carry this user")
- Registration management:
  - Capped registrations (We can only have 30 accounts on this node)
  - Viral nodes (registration with invites from anybody on the node already)
  - Slow-viral nodes (^ they only get limited registration codes)
  - Trust nodes (registration if the node has already heard of you and trusts
    you)
- CSAM scanning & blocking (with API key)
- Passkey security for users
- Email password recovery (with API key?)
- Hostile pass: deep security review

### Safety

- sync-request floods: malicious nodes can DDoS with sync-requests, probably?
- **Posts hotlink through their link cards** (found 2026-10-18). The publish
  bake copies a post's embedded pictures, but a web address alone on a line is a
  turbolink, and the card draws it straight from the web: a picture's address as
  the picture (marquee-turbolink's `imagePlugin`), a page's as a card with its
  `og:image` (`net::unfurl` hands the URL to the client). PROJECT_PLAN says the
  renderer must never quietly hotlink the origin. Either bake the card's picture
  the way an embed is baked, or draw cards' pictures through the node.

### Sync

- A flake in `follow_ceiling.cjs` (seen 2026-10-06): "scrollback backfills
  beneath the floor" reached 260 of 300 posts once under a full `just ci`, then
  passed three times alone and in the next full run, on the same tree. Paging
  back stops short under load; find what it races before it turns up red on
  `main`.
- Peeks and budgets — PROJECT_PLAN's "Peeks, ceilings and pins" (2026-09-05):
  every exchange budgeted, a first look at a stranger held as a shape (identity,
  annotations, twenty posts as fragments) with a footprint and an expiry, the
  identity chain capped; public pins (a `pin` annotation, the pinned strip,
  pinned fetched first) as slice 4; five slices, all built 2026-09-05.
  Residuals: a misbehaving peer for the rig, a backoff on "busy", snapshots.
  Residual: a misbehaving peer for the rig, so the deadlines and the flood
  ceiling get a proof beyond the unit gate.
- Frontier refresh grew 4 -> 27ms per fold across an 8x80 test-data run
  (2026-08-28's quadratic hunt left it as the one unexamined tail):
  `memo_public_anchors` or the fingerprint walk scales with something - find
  which, with the "fold legs" line.
- Shallow sync: our first sync from a dense user is yuuuuge
- Detected equivocation kills the key that generated it
- After a restore-from-backup, try to sync with ANYONE ELSE to make sure we
  aren't accidentally equivocating
- What's the UI for this?

### Mixtape & Radio

- a mp3 browser
- **Remote-control your other players** (Curtis, 2026-10-13: "cross-network",
  and a bigger task of its own): from one device, see the hrseAmp players
  running on the persona's other devices and nodes - what each is playing - and
  play, pause, skip or change the volume on them.

### Desktop

- **Linux: the webview may have to go** (Curtis, 2026-09-28, trying the desktop
  build on Linux): WebKitGTK showed no pictures - the node keeps every picture
  as AVIF, and whether WebKitGTK decodes AVIF depends on how the distro built it
  (SVGs, the identicons, drew fine) - and felt far slower than Chrome or
  Firefox. First step taken: every desktop app has the ordinary sign-in now, and
  on Linux the sign-in points to the system browser. Still open: whether Linux
  keeps a window at all, or opens the browser at launch instead, and **the way
  back with no tray** (stock GNOME shows none without an extension).

### Server nodes

Two tasks, split on purpose (Curtis, 2026-09-25): packaging for the widest range
of deployments, and then an easy path for people who want one.

- **Sample compose files** - documented, with and without a bundled HTTPS proxy.
- **Restore from a backup in the server/device settings** - the Backups page
  makes, lists and downloads them (2026-09-25); putting one back still means
  stopping the node and unpacking by hand.
- **A wedged node** - the supervisor restarts a node that exits, not one that
  stays up and stops answering `/health`; a liveness watchdog is the missing
  half, if a wedge is ever seen.

### Revalidation (2026-10-07)

A body or thumbnail asked at a bare address is revalidated at every use, and the
node can only say 304 after the work it would do to serve it: a private body
opens the whole store (ownership, two keystore files, every epoch key unsealed,
the fold's catch-up, the head row); a public one checks the shelf and the peek,
re-verifies a fragment's proof or catches the public lane up. An address that
names its version is answered `immutable` and never asked again - done for
private thumbnails (`?v=<head>`, 2026-09) and Drawing's pictures (`?v=`, the
private body door, 2026-10-07). Left:

- **Images embedded in notes** - a note's text carries
  `/api/identity/…/docs/<doc>/body/<name>.<ext>`, bare, and the marquee renderer
  has no image hook to add the doc's head (its hooks are `turbolink`,
  `directive` and `span`). One `image` (or `src`) hook in
  `@cube-drone/marquee-react-renderer`, and `doccache.js`'s `versionedBodyUrl`
  does the rest.
- **Public post words on every card** (`/id/…/docs/<doc>/body`) - feed rows
  carry no version the node can check. `updated_ms` is the head's time, but a
  fragment's header has no time of its own and two edits can share a
  millisecond, so the safe version is the content hash: a `feed_journal` column
  for it (a node rung, and the fan-out writes), and the public door answering
  `immutable` when `?v=` is the hash it serves.
- **Kept tags for public words: measured, not built** (2026-10-07). With the
  kept stores and kept private body tags in (HISTORY), a private body's
  revalidation answered from memory costs the node about 0.2 ms; a public post's
  words, from a held chain, about 1-2 ms (debug build, the node's own
  `time.busy`). The public answer depends on far more than the private one -
  speculative, peek and hosted state, the posts floor, the fragment shelf
  (rewritten constantly by `checked_ms`), takedowns, `?via=`, the reader - and
  can fetch over the network mid-request, so a cache there costs a dozen
  invalidation inputs, one of them a takedown that must never answer 304, to
  save a millisecond or two a card. Not unless a fragment-served stranger's post
  (which re-verifies its proof per request; not measured) shows a cost that
  earns it.

### Sync status (plans/SYNC_STATUS.md)

- **Why the desktop's dial by id found nothing** (2026-10-07's migration: "No
  addressing information available"). Discovery itself checks out: both the
  server's and the desktop's endpoint ids resolve at dns.iroh.link (checked
  2026-10-07, a home relay each, as iroh 1.0 publishes), and a packaged desktop
  runs `mainline`. iroh puts the cause under that message - "No address lookup
  configured", or "All address lookup services failed or produced no results"
  and each service's error - so the full desktop log line says which; without
  it, a transient miss is the likely story, and the address memory (step 7)
  covers a computer the server has dialled either way. Not the serving records:
  their republish failures were 3 in about 96 passes over 24 hours, and pkarr
  reports the slower of the DHT and the relays, so a warn there need not mean
  the record is missing.
- **The desktop's next sync report** (piece 7) - once both computers run the
  build with it: whether the server's pushes still arrive as resends (the one
  half of the `sent=5000 received=0` loop the private-frontier fix doesn't
  explain - a desktop memo behind its entries would, and now heals), and whether
  chain 7 climbs past 3,601. Also blob `40ec7044…`, refused with iroh-blobs'
  internal-error code every minute: which document it is, and whether the server
  holds it whole.
- **Stuck's numbers on a real pair** - four exchanges no closer, eight kept, a
  try every ten minutes while stuck: agreed, not measured, like the cloud's.
- **Tune the cloud's thresholds on a real large sync** - the starting numbers (5
  s or 50 entries, 10 bodies, 10 s of network work, 3 s hold, 5 s linger) were
  agreed, not measured.
- **The busy faces, seen** - the debounce and the precedence are unit-tested and
  the idle cloud was seen in a page; an arrow or the sun hasn't been watched on
  a real screen yet.

### Query plans (the 2026-10-07 audit)

Every production statement in `node/src` was run through `EXPLAIN QUERY PLAN`
against freshly migrated node and user databases, and the scans, sorters and
correlated subqueries traced to their callers; HISTORY's Turso 0.8.2 entry
re-planned them all. Plans on an empty database are taken to be production's:
Turso keeps no statistics. Each fix goes the way the fold read's did: a timing
test, the change, then a plan assertion so it cannot come back. Worst first:

- **The peek-expiry claims flaked once under the full suite** (2026-10-07) -
  `peek_footprint.cjs`'s three ("the shelf came again" 0 vs 20) failed in one
  `just ci` of four on the same code, passed alone twice. Timing under load,
  most likely (the evict beat and the look's refetch); unproven - if it comes
  back, its node logs say whether the refetch ran.
- **Scratch's slow idle room-sync passes** - about 1.2 s with 4-8 ms of lock
  wait. "room-sync" is `chat::sync_pass` (`lib.rs:649`), not the pulse the audit
  first blamed: it reads the small `rooms_open` table, then pulls each open room
  over the network, so the time is probably the network's. The full log line's
  `db_exec_ms` says which.
- **Left as they are, with the reason** - the market's emoji window walks every
  tag annotation (`annotations.rs`, `emoji_noted_between`), once a day over a
  month at most, as its own comment accepts; public post listings scan and sort
  the persona's heads (`documents.rs`, the public lane's pages), one row per
  post, cheap until somebody posts thousands; `storage::all` (`storage.rs`, 761
  ms once on scratch) serves only the admin People list. Each is a partial index
  or a per-persona memo away if it starts to show.
- **`entries_page` needs an index before it is routed** - the POSTS log pages
  (`imaol.rs`, `entries_page`) sort every POSTS entry by
  `(timestamp_ms, seq, entry_hash)` per page, and its row-value cursor cannot
  seek. Nothing but its own tests calls it yet (`store.rs`'s `AppendLog::page`,
  Tier 4S); whoever routes it owes it a user-ladder index on
  `(service, timestamp_ms, seq, entry_hash)` and the continuation shape
  `rows_after_cursor` uses.
- **A slow single-row lookup on scratch** -
  `SELECT 1 FROM identities WHERE root_pubkey = ?1 AND account_id = ?2`, a
  primary-key read, logged over 250ms once; the timer starts after the statement
  lock, so only a file-lock wait or a machine stall explains it. Unplaced: if it
  recurs, its neighbours in the log say which.
- **Keep the audit as a standing test** - a test that pins the plan of every hot
  statement, so a planner surprise (or a Turso bump) fails CI instead of
  surfacing in a server's logs. Turso's known quirks, for whoever writes it: a
  range on a column after an unpinned one is not seeked (pin `instance`); it can
  pick a worse index over a fully pinned primary key; row values never seek;
  `IN (…)` on a non-leading column scans.

### Frontend performance (the 2026-10-08 audit)

From a Firefox profile of slow typing in Writer, then a read of the whole client
for re-render scope and per-render work. The ledger-poll freeze, the date
formatters, `t()`'s fast path, the memoized notes rows, and the audit's first
round - the shell's whole-table reads, memoized chat lines, feed cards and
Marquee bodies, the name/picture/relative-time caches - are done (HISTORY). Two
facts sit under most of what's left: Dexie's `liveQuery` wakes a `toArray()` or
`count()` on ANY change to its table and hands back fresh rows, and Preact
re-renders on any fresh object. An autosave writes `docs` every few seconds
while anyone types. Worst first:

- **The bundle** (1.74 MB): Phosphor 347 KB - every icon ships all six weights
  and the app draws duotone (and a few bold/fill), so a duotone-only set is ~280
  KB off; vim 122 KB (`codemirror-vim-core` 95 + 27 - not the 35 the vim entry
  said) loaded for everyone, lazily loadable when the pref is on; gemoji 51 KB
  for the `:` picker, lazily loadable too.
- **What the first round left standing**: a chat keystroke still re-renders
  `Room` itself - the floor's per-line `veilsMedia`, `trustOf`, and the draft's
  own turbolink and user-card parses - since the lines skip but the room doesn't
  (moving `draft` into the composer is the rest of it); the feed page still
  reads every doc on each save (`feed.js:755`) and rebuilds its stream, though
  its cards now skip; and the cards' and lines' comparators stringify their rows
  (cheap next to a render, not free).
- **The editor parses each keystroke three times** - marquee-codemirror's field,
  `useTurbolinks`, `useUserCards` (five in side-by-side). Debounce or share the
  two effects. Upstream (Marquee): its block cache keys on `span.start`, so
  every block below the caret misses on each keystroke - plans/MARQUEE.md has it
  with the rest of what's handed over.
- **Polls that set fresh state when nothing changed**: Nags' list (30 s,
  `notifications.js:183`), chat's floor (15 s, `chat.js:1105`) and room list (30
  s, `chat.js:2221`). Compare before `setState`.
- **Lists**: `orderDocs` twice per notes render, unmemoized, `parseClaimed` in
  its comparator (`notes.js:552,585`); the people sort over every contact per
  keystroke (`people.js:175`); `matchDocs` splitting every token bag per query
  (`search.js:37`); `NoteRow`'s comparator stringifies two docs per row per
  render (cheaper once the shell stops re-rendering per save; a field compare
  would be cheaper still).
- **Paint**: the CRT's two full-screen overlays and, in light-on-dark
  colourways, a `text-shadow` glow on every glyph. A profile with the CRT off
  says whether it's the paint cost the typing profile saw (4-5 ms a frame).
- **Drawing**: each stroke re-sorts, re-validates and re-serializes the whole
  history and repaints every layer - only felt on large drawings.

### Marquee Promises

- Marquee provides fixtures for drop-in functionality: do we still have a use
  for those?
- Marquee provides tools to build whole websites: do we still plan to let users
  host a geocities-style-page?
- We could do better marquee completion; right now we hardcode a bunch of
  Marquee stuff but we could do better at pulling Marquee information directly
  from the spec or active version.

### Mobile

- oh this one's hard as fuck
- idk defer defer
- does this connect to a federated node or fully run the protocol in rust?
- **Android, in CI only** (plans/MOBILE.md, _The Android build_): both jobs
  green and the first APK installed (2026-10-08: boots, syncs over iroh, picks
  up after the background). Next: confirm the certificate fix - no
  "rustls-platform-verifier" panics in the next `adb logcat`; make the signing
  keystore and set `ANDROID_KEYSTORE_BASE64` / `_PASSWORD` /
  `ANDROID_KEY_ALIAS`; check the system-bar padding on the phone (the header
  clear of the clock, the app bar's teal under the home/back bar, a rotation,
  the keyboard); boot the node off the main thread. Only then
  `ANDROID_IN_RELEASE=true`, and `ANDROID_ON_PUSH` back off.
- **hrseAmp on Android** (plans/AUDIO.md, section 10): verified on a phone on
  the `android-player` branch, which wants merging to main. Left: voice search
  in the car ("play Giorgio by Moroder"), and the desktop app's media keys (one
  test, section 10's _Elsewhere_).

### Real-Time Chat

- The "seed" is shared, like a Post would be, and can be rebroadcast, also like
  a post would be

### Weird Ideas

- Anki-Style Flashcards
- Minesweeper/Solitaire
- VN Engine
- Whiteboard/shared board
- Post Signatures
