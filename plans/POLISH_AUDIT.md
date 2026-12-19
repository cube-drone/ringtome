# Polish audit: broken windows and rough edges

An audit on 2026-12-17, at `c8935b9e` (0.7.10, lunar-yard), asked for as "a
comprehensive report of broken windows and rough edges": bugs, things that feel
wrong, unintuitive, weird or unexpected, and code that is hard to read. Line
numbers are as of that day. The _Fix first_ items were fixed the same day, one
commit each. On 2026-12-19 a second batch, the items small and safe enough to
fix without a ruling, went the same way - thirty-six commits, each ending with
the audit line it answers ("POLISH_AUDIT, <section>: ..."), each saying in its
message what was checked and what was left. The rest of the list stands.

Eight passes made it: a new user's walkthrough of the running app on two scratch
nodes (headless Chrome at 1280x900 and 390x844; screenshots were kept outside
the repo), the client code, the words on screen, the node's Rust (in two slices,
`identity/routes.rs` on its own), the protocol and sync layers, the documents
against the code, and the tooling, tests and CI.

Each item says how far it was checked: **live** (seen happening on a scratch
node), **checked** (re-read in the code a second time, after the pass that found
it), **read** (followed through the code once, not exercised), or **suspected**
(the reading points at it, the code path wasn't confirmed end to end). Severity:
**broken** is wrong behaviour, lost data or a security gap; **rough** works but
surprises, misleads or costs time; **nit** is taste and consistency.

## Fix first

The broken items, across every area, roughly most serious first.

**All 23 fixed, 2026-12-17**, one commit each, its message ending "POLISH_AUDIT
item N." (`git log --grep "POLISH_AUDIT item"`), with a test where one could
fail. Left undone, each said in its commit: pruning old backups (10), a
`strings-check` that sees literals in ternaries (22), `release.yml` checking CI
itself (19), and the dead PROJECT_PLAN header names inside GODOT, DESKTOP,
MOBILE and PROJECT_PLAN (23).

1. **A key in the tree can steal another parent's new child** (checked).
   `proto/src/crown.rs:212-226, 296-299`: the tree grows by rounds (depth), and
   within a round by pubkey order; the first `authorize` naming a child wins and
   every later one is refused as "child key already present in tree". The child
   never countersigns. So a shallower key, or a same-depth key with a smaller
   pubkey, can authorize a child a senior parent just published, become its
   parent and its senior, and repudiate its whole subtree; the honest parent's
   later children then fail the usurper-stamp check too. Rule 3 says rank, never
   processing order, decides authority. Needs an insider key (a compromised
   device not yet repudiated) - which is exactly CROWN's adversary. No test has
   two parents authorizing one child. _Direction:_ settle a duplicate child by
   the authorizers' rank paths, or have the child countersign.
2. **Leaving a chat room freezes it for everyone else on the server** (checked).
   `state.live` is keyed by room alone (`chat.rs:217-290`), and
   `room_leave_handler` (`identity/routes.rs:1793-1795`) calls `leave_live`,
   which aborts the room's topic task. Every other persona on the node keeps an
   open socket that gets no more messages, with no error. A second persona's
   join also reuses the first one's `RoomLive` (built with the first viewer's
   root). On a shared server this is live today. _Direction:_ key by (persona,
   room) or count viewers.
3. **Open redirect on custom domains** (checked). `domainsite.rs:185` keeps
   empty path segments, so `/ringtome/user/<seg>//evil.com` becomes
   `Location: //evil.com` (`:198-199, :250`), and `/@slug//evil.com` the same
   (`:258`). `sent_home` already trims slashes; these arms don't.
4. **Identity-chain forks don't converge** (read; the duplicate skip checked).
   `net/sync.rs:966-986` counts any arriving identity entry at or below the
   stored head as a duplicate without comparing hashes. If the crown's fork
   winner arrives second it is never stored, its successors fail against the
   stored loser, and the next `Crown::build` no longer sees the fork. Two nodes
   that saw the branches in different orders keep different identity chains for
   good - while `has_public_equivocation` (`:1305-1308`) leaves identity chains
   out because "the crown sees both branches".
5. **A device that has written in more than ~60 rooms can't be revoked "now"**
   (checked). A "now" revoke anchors every chain the target wrote
   (`identity.rs:802-810`, per room instance), and `Revoke::encode` refuses more
   than `MAX_ANCHORS = 64` (`proto/src/registry.rs:1082-1088`, whose comment
   predates per-instance chains). The revoke fails with an internal error
   exactly when a stolen device needs cutting off; only a genesis cut works, and
   that throws away the device's honest history.
6. **A peer can wipe the held prefix of a chat or followed-posts chain**
   (checked). On a seq gap the gate deletes every stored row below the arriving
   entry and adopts it, without checking it against anything held
   (`net/sync.rs:1123-1146`). `service_allows_suffix` includes `CHAT`, so it
   applies to a hosted persona's own sibling devices' room lanes, against
   "agenting stays full-fat"; the comment above it still says "the list is
   exactly the inbox tiers" (`:73`). Rows deleted this way aren't refolded. A
   room node holding a suffix can trigger it without malice.
7. **Reloading during the spare-key screen loses the spare key for good**
   (live). After "This is your spare key… We can't show it again", a reload
   lands on the launcher with no key, no confirmation and no display-name step;
   nothing in Settings re-issues one or says it was never saved. No
   `beforeunload` guard exists anywhere in `node/js`.
8. **A commodity lot can be sold twice, minting money** (read; the
   check-then-write checked). `commodities.rs:519-536` checks what the lot holds
   and then writes a sale under a fresh id; the ledger fold pays every sale
   record without capping a lot's sales at its units (`bank.rs:1876-1886`). Two
   sells at once - or from two computers - both pay. Bond and unlock purchases
   have the same check-then-write (`bank.rs:2014-2030, 2138-2150`), and the
   comment says overdraft needs two computers when one is enough.
9. **Leaving a server leaves things behind** (read). Admin eviction
   (`accounts.rs:171-191`) only detaches: the persona's signing key file and
   push subscriptions stay. Neither eviction nor `leaving::leave` removes
   `data/exports/<root>.zip` (`export.rs:228`) - a decrypted plaintext copy of
   the whole persona - or the cached private notebooks in `data/epubs/`. Two
   teardown paths that have drifted; one should serve both.
10. **Backups and exports get default file permissions** (checked). Both are
    written with plain `File::create` (`backup.rs:298`, `export.rs:367`), so
    usually 0644, though a backup carries `envelope.key` and every signing key
    (the keystore writes 0600). Old archives are never pruned, and failed runs
    leave `.partial` files and `.staging-*` directories.
11. **The 25th OAuth reconnect fails after spending its code** (read). Each
    connect mints a fresh API key that never expires; `token_handler` redeems
    the code first and then mints (`oauth/routes.rs:120-155`), so at `KEYS_MAX`
    (25) the client gets `invalid_grant` after the person saw "approved".
12. **Replying to a post shares it - even a sealed one** (live, and read). A
    reply pins the parent to the replier's rebroadcasts ("a reply is a
    recommendation"); the composer says only "replies are public". On the
    scratch node a reply paid out the "Share someone else's post" contract
    before Sharing was bought, and the front page said "passed this along".
    Worse (suspected): `share_one` (`identity/routes.rs:5395-5449`) is a drifted
    copy of `rebroadcast_handler` without its "group posts stay in the group"
    and "sealed, not onward, is not passed along" refusals, so a reply to a
    sealed post puts a pointer to it on the replier's public chain.
13. **Newer rooms stop ringing for a busy poster** (read).
    `chat_rooms_with_seen` (`identity/routes.rs:3584`) and `sync_held_handler`
    (`:5946`) take the persona's own rooms from `public_docs(db, None, 500)`,
    oldest first, so rooms past the 500th public doc never count toward the chat
    badge or alerts. The chats list was fixed for exactly this
    (`documents.rs:1602-1604`); these two copies weren't.
14. **Arrow keys move the document behind Writer's delete confirm** (read).
    `useArrowNav` (`doc/docapp.js:161-185`) doesn't check for an open modal, as
    amp and notes do. With focus on "cancel", ArrowLeft/Right changes the
    document underneath, and confirming then deletes the one navigated to.
15. **Wordaga's saved game is per browser, not per persona** (read). The storage
    key is a fixed `'wordaga-today'` and the board key `day-${day}`
    (`apps/games.js:559-575, 1160`), so a second persona opens the first one's
    board; a finish restored from storage never fires `onWon`.
16. **Deleting a mixed selection in hrseAmp ignores other people's songs**
    (read). `deleteSongs` (`apps/amp.js:283-287`) sends others' songs to the
    trash only when the selection holds none of yours; otherwise they are
    skipped and the toast counts only yours.
17. **A failure listing personas invites you to make a duplicate one** (read).
    Any `/api/identity` failure becomes `state 'none'` (`persona.js:178-181`),
    which shows "Nobody lives here yet" and "create a persona".
18. **Local `just ci` is red on a tree CI calls green** (live). The local Rust
    1.96 clippy flags `nonminimal_bool` at `node/src/epub.rs:1389` and
    `node/src/roster.rs:5703`; CI's 1.99.1 doesn't, and `just lint` passes
    `-D warnings`. CLAUDE.md's "green locally is green on the action" is false
    until the toolchain is pinned in one place (no `rust-toolchain.toml`; CI
    pins inline, `Cargo.toml` says 1.96, current stable may not build turso).
19. **Release 0.7.9 went out while CI on its commit was red** (read). The MCP
    pictures claim failed 5 of 5 on runs 47285353566, 47289712031 and
    47453976673; neither `release.mjs` nor `release.yml` looks at CI.
20. **The Quickstart's own commands fail on a fresh clone** (read).
    `cargo build`, `cargo test`, `just build/check/lint/test-unit` all fail
    until `just ui-build` has made the bundles `ui.rs:29-30, 52`
    `include_str!`s. `just scratch` fails the same way on `av1play.wasm` (live).
21. **`just integration` leaves echo's PID file behind** (read). Cleanup
    (`node/justfile:710-711`) removes a..d only; the next run's stale sweep
    `kill`s whatever PID echo's file names, which after PID wrap could be
    anything. The health-failure dump skips `-e.log` too.
22. **Copy that bypasses the strings system, in high-stakes flows** (read).
    `strings-check` passes, but misses literals in `${x || '...'}` fallbacks and
    ternaries: the "remove this computer / leave this persona" modal titles and
    labels (`computers.js:48-50, 93-97, 119-124`), the sign-up name check
    (`auth.js:157-159`), the upload queue labels and the "OK" note
    (`doc/upload.js:66-75, 625-628`), and `request failed (${status})` from
    `net.js:206/232/244`, which is what a proxy 502 looks like to a person.
23. **README and plan headers say "nothing built" about built things** (read).
    See _Documents_ below; a stranger's agent repeats the map, so the map being
    wrong is a user-facing bug for the "point your Claude at the repo" pitch.

## The app, as a new user meets it

**First run**

- **rough** (live) "new here?" is a sign-up form and nothing else - no sentence
  about what the thing is; the faded marquee is the only explanation.
- **rough** (live) An account "name", then at once a "persona" with a different
  random name; the two layers aren't explained, and nothing says the sign-in
  name isn't what people see. "This computer becomes you too… when you" ends a
  paragraph and "bring your persona from another computer." continues inside a
  full-width button.
- **rough** (live) After a failed sign-in, "lost your password?" pops the
  browser's "Please fill out this field" on the spare-key box at once, and
  carries the wrong password just typed into **new password**.
- **rough** (live) Sign-up rules appear only after submitting, one at a time,
  call the field "username" while it's labelled "name", and the charset error
  shows twice.
- **rough** (read) Sign-up is `register` then `login` (`auth.js:102-114`); if
  the login fails, retrying says "name taken" for the account that now exists.
- **nit** (live) The first random persona name offered was "error-spew"; others
  were "elude-daily", "those-prize". Names that read as system messages could be
  filtered out of the word list.
- **nit** (live) Spare-key screen has "download it" but no "copy", and the key
  is tiny. "Now with 0000001 active users!" on a node with no accounts. On a
  phone the title orphans the "2" and the tabs wrap 2+2. The download tab sends
  Linux to a GitHub markdown page and says the server runs `main`.

**Launcher and quickbar**

- **rough** (live) Recent hexes are inserted between home and Settings, so app
  positions shift as you work; after 20 minutes the bar held 14 items, three of
  them near-identical megaphones.
- **rough** (live) A recent post's launcher tile is labelled with raw markdown:
  `![untitled](/api/id…`.
- **nit** (live) A drawing's recent hex stays blank long after it has strokes.
  Tile labels shrink with name length. Two or three empty heptagons end the grid
  and read as broken tiles. The bottom bar shows `main` and `@097.80` with no
  label (a branch name and Swatch beats).

**Persona and profile**

- **rough** (live) Your own profile's back button says "back to hrseNeighbors™"
  wherever you came from - and for a new user that app is locked, so "back" is a
  paywall card.
- **rough** (live) A fresh profile has no call to action: the ceremony promised
  "a name and a picture come later", and they are two clicks deep.
- **rough** (live) The profile form mixes save models: @name and domain claim at
  once, name/bio/colorway wait for Save, and per-browser toggles (CRT,
  snowflakes) sit among per-persona fields. Unsaved edits vanish on navigation
  with no warning.
- **nit** (live) The address shows as a bare path
  (`/ringtome/user/G7NZ…?via=…`), not a URL to paste. "0 / 0" in the banner has
  no label. Your own profile's filter says "filter **their** posts…". Two nodes
  on one machine both called themselves "asceticbot".

**hrseBank, the Market and contracts**

- **rough** (live) "fine print" is a link that goes to the app the contract is
  about; on desktop the fine print itself is only a hover tooltip
  (`apps/bank.js:73`), with a help cursor.
- **rough** (live) Choosing **fan** also publishes trust (`pure/stories.js:21`);
  the other side's Nags says "publishes their trust in you". And the ladder's
  words run backwards: **follow** is the secret one, **quiet follow** is "I
  might be interested", and the public follow is **fan**.
- **rough** (live) A ledger row says "used the app on 2026-12-18" beside a "Dec
  17" date: UTC day key against local time (`apps/bank.js:153`).
- **rough** (read) Asking first is inconsistent: unlocks confirm
  (`apps/bank.js:323`); commodity buy and sell and bond sell don't
  (`:416-430, 596-611, 636-645`), and a successful buy says nothing. After a
  purchase, nothing says where the new app went.
- **nit** (live) "1 lines" (`apps/bank.js:277`, not pluralised). Cards you can't
  afford grey out whole instead of saying how much more you need.

**hrseFeed, posts and replies**

- **rough** (live) No obvious way to put a drawing in a post: it's under edit →
  image, and the contract says "share a post containing any drawing" without
  saying how.
- **rough** (live) Reply takes two clicks; the composer opens below the fold,
  unfocused, and is the full document editor (title "untitled", file, edit,
  tags).
- **rough** (live) Images that aren't ready on the first request stay broken
  until reload: your own drawing in the composer (first GET 202) and a remote
  person's post images (first GET 404 while fetching). Nothing retries.
- **rough** (read) Feed "load more" merges a cursor page without the
  stale-request check first pages get (`feedstream.js:170-176`), so changing
  sort mid-load appends the old sort's posts.
- **rough** (live) On a phone a long post title runs under the back button.
- **nit** (live) "feed curiosity: explorer" is unexplained; "save filter" is
  offered with no filter; "turn off comments" sits outside the composer card;
  the composer has no placeholder.

**hrseWriter, notebooks and documents**

- **rough** (live) The title is an input whose placeholder "untitled" is at near
  full contrast, so it reads as a label; a note starting `# Shopping list` stays
  "untitled".
- **rough** (live) The tags, date & description panel covers the top of the
  document instead of pushing it down.
- **rough** (read) Deleting a notebook deletes its members one by one with no
  progress (`buckets.js:275-280`); a failure halfway leaves half a notebook and
  a vague toast. `members` (`:246`) includes documents filed in other notebooks
  too, which the all-caps warning doesn't say.
- **rough** (read) "Delete" means different things: hrseAmp has a trash with
  undelete; Writer, Drawing and Files tombstone with no restore UI while the
  tooltip says "its history is kept" (`editor.js:711`); feed "discard" skips
  `optimisticDoc` (`apps/feed.js:145`).
- **rough** (read) No unsaved-changes warning on close; documents over ~60 KB
  can't use keepalive (`pure/keepalive.js`), so the last 10 seconds can be lost.
- **nit** (live) The notebook picker overlaps the list; Drawing has two undo
  buttons and no redo shortcut (`doc/drawing.js:1962-1970`, which also works
  under a modal); the canvas gets ~500px of a 1280 screen.

**hrseChat**

- **rough** (read) Enter always sends (`apps/chat.js:1215-1223`); Shift+Enter is
  the only newline, so a phone can't write a multi-line message.
- **rough** (read) Deleting a line has no in-flight guard (double click, two
  deletes); "leave" has no confirm and swallows errors (`:1711-1719`); pin
  failures snap back silently while hrseAmp's pin toasts.
- **rough** (read) The line menu (react, reply, copy, edit, delete) is
  `display:none` until hover (`apps/chat.css:456-472`): unreachable by keyboard,
  and on touch it depends on a tap faking hover. Same for tree row actions
  (`doc/tree.css:197-206`).
- **nit** (live) "IMS" header shows even without Chats for two, with no empty
  state. A stranger's lines render small and grey with no explanation.

**hrseNags, Neighbors, Games, Settings**

- **rough** (live) Opening hrseNags doesn't clear its badge; only "mark all
  read" does.
- **rough** (read) After a persona switch, notifications show the previous
  persona's list, and "mark all read" can write its watermark to the new persona
  (`apps/notifications.js:224-246`).
- **rough** (live) "help & bugs" leaves the app for a bare page with Title Case
  headings, "Horse Drawing Tycoon (me)" without the 2, no `mailto:`, and jokes
  rather than help (nothing on spare keys, adding a computer, what a persona
  is). On the desktop app it renders "the operator of this website, available at
  you: this server is the app on your own computer" (`HELP.md:14-15`,
  `frontmatter.rs:375`).
- **rough** (read) Group public/private can't be changed later, and only a
  tooltip says so (`groups.js:165-180`); Enter in the name field does nothing.
- **nit** (live) Two address boxes at once in Neighbors. Wordaga's dice money
  isn't related to HorseBucks anywhere. Settings headings come in three styles.
  "developer options" (H$1,000,000, make me a node_admin) - worth confirming
  it's hidden in release builds. The delete-me paragraph is alarm red and says
  "Its key here retires".

**Errors and robustness, across apps**

- **rough** (read) Failures that look like empty states: the hrseAmp library
  (`{sounds: []}` on error, `amp.js:1478-1484` - your music looks gone), people
  directory and suggestions (`apps/people.js:187, 204`), notifications (no
  loading or error), RSS (renders nothing). Tell "couldn't load" from "empty".
- **rough** (read) Any `whoami` failure signs you out (`auth.js:82-88`), and
  nothing handles a 401 mid-session; an expired session just makes every action
  fail.
- **rough** (read) The `ErrorBoundary`s only `console.error`
  (`index.js:1315/1339/1350`); in Preact 10.29 a boundary that sets no state
  isn't treated as handled, so a crash is a blank or frozen app.
- **rough** (read) Browser network errors reach people verbatim ("Failed to
  fetch", "Load failed"): `apiOnce` doesn't catch fetch rejections
  (`net.js:152`), and the text and bytes readers drop the server's message.
- **rough** (read) Nothing says the node can't be reached: the mirror and chat
  sockets reconnect silently, and the sync cloud can say "pulling" forever.
- **rough** (read) Optimistic updates roll back silently or not at all: amp
  thumbs keep the new state on error (`amp.js:258-267`); tags and reactions
  vanish when refused (`postentry.js:1370-1463`); held-reply approve swallows
  failures (`postpage.js:638-649`). One rule - roll back and toast - would do.
- **rough** (live) `/ringtome/user/notarealuser` is a bare page outside the app
  talking about "/id/", with no way back; `/whatever` is a blank 404.
- **nit** (read) `downloadFile`'s 202 loop has no limit and survives navigation
  (`net.js:84-101`); `logout` swallows a failed POST, so a reload signs you back
  in (`auth.js:117`).

**Accessibility and consistency**

- **rough** (read) Mouse-only lists: chat room rows, the group divider, IM
  candidates, RSS rows, every Writer/Drawing/Files tree row, hrseAmp's recently
  played (`div`/`li` with `onClick`, no role, tabindex or keys). The codebase
  has three `tabIndex` uses.
- **rough** (read) The generic `Modal` (`modal.js:21-52`) doesn't move focus in,
  trap it, return it, or label itself; each modal's Escape listener sits on
  `document`, so stacked modals all close at once.
- **rough** (read) Two confirm layouts with buttons in opposite orders: `askYes`
  (cancel first, focused for danger) against hand-built ones (go first, nothing
  focused) in chat, postentry, publishbar and bookcol.
- **rough** (read) About ten hand-written outside-click menus, none closing on
  Escape, already drifted (`mousedown` against `pointerdown`); six
  `aria-expanded` in the codebase. One `usePopover` would replace them.
- **rough** (read) In hrseAmp, Space plays and pauses even with a button focused
  (`amp.js:2437-2460`).
- **rough** (live) Link-styled buttons carry the raised bevel (a stray right and
  bottom edge); unclassed `<a>` tags render in browser-default `#0000EE` blue
  (Terms, Market, Nags and "in reply to" links).
- **nit** (live) Range sliders in three styles; native date, time and select
  controls unstyled. (read) The header search inputs have no label; the column
  resizer has no role or keyboard control. Breakpoints are consistent at 900px
  apart from 720px (`index.css:189`) and 500px (`doc/editor.css:350`).

## Words on screen

Measured against COPY.md and GLOSSARY's cozy-UI mapping. `en:N` is a line of
`node/js/locales/en.js`.

**Engine-room words leaking to people** (read)

- **broken** "node" on the most-seen surfaces: the header search placeholder on
  every page, "search this node…" (`en:1931`); the logged-out front page, "on
  this node", "nobody has said anything on this node yet"
  (`en:1984-1987, 2018`); the sign-in screen's "import user" tab, "you need an
  account on this node to host your user" (`en:778`); the page descriptions
  given to search engines (`crawl.rs:537, 550`). Plus about twenty more in
  persona, reports, moderation and nodeface strings
  (`en:2244-2267, 2543-2573, 3244, 3269`). `moderation.a-node` already says "a
  server".
- **broken** The protocol name on screen: "A real address starts with
  /ringtome/user/" (`en:2745`), against the Two names rule.
- **broken** Adoption errors in raw protocol: "that key is already in the tree",
  "our key is not (yet) authorized on the identity chain…" (`en:3111-3119`).
- **broken** The sync page shows "chains" and "entries" rows and "it had {n}
  entries this computer didn't" (`en:2799-2833`); GLOSSARY says these words
  never surface.
- **rough** "rollout" for publishing a book (`en:610-611, 1100, 1114-1115`);
  "bucket" for notebook (`en:1014, 1357, 3337-3338`); "door" in errors ("only a
  drawing publishes by this door", `en:3152, 3330-3331`); "head", "body",
  "bytes", "pubkey" in errors (`en:1458, 3055, 3192-3206, 3316-3395`); "retire"
  in the leave flow (`en:1042-1045`); `node_admin` as a word
  (`en:1069, 2981, 2998`); "hold your horses ({action})" with an identifier and
  no wait time (`en:3299`).
- **rough** Developer-format errors (`en:3143-3145, 3183-3187`) - fine for the
  API, worth confirming the UI can't trigger them.

**One thing, several names** (read, some live)

- **rough** The machine you're on: server, node, computer, machine, place,
  device - and on the desktop app "this server is busy syncing" describes your
  own laptop (`en:2787-2829`).
- **rough** The people feature: Friends (Market), hrseNeighbors™ (app),
  `/ringtome/people` (route), "people" (header), and "Neighborhood" in the chat
  empty state (`en:347`), which no app is called.
- **rough** Two-person chat: IMs, private chat, chat for two, chats for two
  (`en:331-345, 978, 2858`); rooms against chats (`en:336-339, 462`).
- **rough** Tag and label are one act under two names
  (`en:664-673, 967, 992, 2404, 3169`); share, pass along and rebroadcast
  overlap (`en:2128, 2338-2343, 2667-2672`).
- **rough** "user" as a noun across the block modal, groups, reports and server
  settings (`en:792-807, 1838, 2112, 2135, 2614, 2674`); "username" in errors
  against "sign-in name" on the form; "log out" against "sign in".
- **rough** GLOSSARY says "account" is never a noun; the copy uses it as one
  (`en:14-34, 786, 999, 1043`). One of them should change.
- **rough** The trust dial has two vocabularies (follow/fan/acquaintance/friend/
  tribe against "never heard of them … met them in person"), and presets offer
  "family" where the dial says "tribe" (`en:2062-2102`).
- **nit** HorseBucks spelled four ways plus H$; the ™ comes and goes; "trusted
  only" explained two different ways (`en:484, 1107`).

**Wrong, unhelpful or off-voice** (read)

- **rough** "your computers" described as "the computers you're signed in on"
  (`en:2180`) - it lists the computers that are you.
- **rough** Bare errors: "no cookies", "not found", "not here", "(still
  processing?)" (`en:2978, 3124, 3170, 3309`); "{n} reports quarantined files"
  reads "reports" as a verb (`en:2934`); "SERVER.md says how" points a person at
  a repo file (`en:2615`); a promised "code of conduct" that doesn't exist
  (`en:2188`).
- **rough** Title Case in a lowercase UI: the block modal, moderation, reports,
  server settings, storage, "Set as Profile" beside "set as profile"
  (`en:792-804, 1272/1292, 1967-1970, 2551, 2608-2614, 2635, 2665, 2769`).
- **rough** colour and color in the same UI (`en:965-990, 1199-1535, 3091`).
- **nit** COPY rule 7: em dashes (`en:621`, `doc/editor.js:711`, `upload.js:75`)
  and hyphens or colons doing a dash's or "because"'s job
  (`en:824, 913, 1039, 1048, 1815, 2168`). Rule 1 fragments and rule 2 trailing
  tags (`en:557, 683, 828, 2050, 2874, 2953`). Exclamation marks and "HDT2" in
  the update notice (`en:2888-2889`). Three dots where the catalog uses "…".
- **nit** The app names and bucket nouns live in `pure/apps.js`, which the
  checker skips, so they can't be translated; server-rendered headings in
  `frontmatter.rs:345-384` bypass the catalog. Modules borrow each other's keys
  (`player.shrink` for "back to the list", `amp.delete-it` in bulk and session).

**Help and legal documents** (read)

- **broken** `NODE_OPERATOR_TERMS_OF_SERVICE.mq:11` says reports reach the
  operator; they go to the moderators you trust, or nowhere.
- **rough** TERMS_OF_SERVICE promises a server "will ask you to agree again" on
  important changes (`:91-92`); there is no re-agreement flow. PRIVACY says
  private chats travel only to you and the people you shared them with
  (`:34-35`), but reporting a chat line gives its key to your moderators.
  PRIVACY's "can't sign in" advice (`:87-89`) never mentions the spare key.
- **nit** "devices" in the legal docs where the app says "computers"; " - " as a
  dash throughout them.

## The node's Rust

**Security and abuse** (read unless marked)

- **rough** Hand-rolled admin checks skip "an API key never administers":
  `bank.rs:435` (the H$1M gift, "unlock everything"), `backup.rs:337`,
  `domains.rs:553`, room archive and unarchive
  (`identity/routes.rs:1729, 1753`). A node admin's API key - an MCP agent's
  included - can mint money and start backups. `NodeAdminSession` exists for
  this.
- **rough** `/api/admin/backup` lets loopback through with no session; on a
  desktop node a cross-site no-CORS POST from any web page could start
  whole-node copies until the disk fills (suspected - depends on the browser's
  private-network blocking).
- **rough** Upload-link bodies (up to 1 GiB single-tenant) are buffered before
  the token is checked (`uploadlink.rs:204-217`).
- **rough** Account enumeration: `check-username` is unlimited; login answers an
  unknown name at once and runs Argon2 for a known one; the doc says it limits
  by name, the handler by IP.
- **rough** The rate limiter's cache has no time-to-live, so old buckets stay
  until evicted (`rate_limit.rs:32-34`); the register limit (2 an hour) is spent
  before the taken-name and password checks, so two taken names lock a person
  out for an hour.
- **rough** The moderation block list starts empty and is filled by a task
  spawned after the accept loop (`moderation.rs:68-82`, `lib.rs:671-676`); if it
  fails, the node runs with no block list until a list changes.
- **rough** Internal error text sent to clients: ingest job tombstones with
  quarantine paths (`ingest.rs:162`), OAuth database errors as 400s
  (`oauth.rs:176-323`), room-join gossip errors (`identity/routes.rs:2131`),
  push subscribe errors (`:3428`), notebook rename errors (`:9476`), the adopt
  door's `DeliveryAck` (`net/adopt.rs:91-94`).
- **rough** `/oauth/register` is open and unlimited and `oauth_clients` is never
  pruned: anyone can fill the 5,000-client cap and close registration for good.
- **rough** `web_address` fetches outbound without spending the unfurl budget
  (`webpath.rs:335-358`).
- **rough** Released slugs get permanent (308) redirects that browsers cache;
  `claim` isn't a transaction, so a race is a 500 rather than "taken".
- **rough** `/api/shell/save` accepts any session, API keys included, without
  the window header its siblings require (`shell.rs:102`).
- **rough** A deputy can get past the mute guards with uppercase hex
  (`identity/routes.rs:1820-1912`, compared as raw strings); the mute probably
  does nothing, but the room is told the creator was muted.

**Correctness and drift** (read)

- **rough** `publish_handler` writes to the draft (made-with, the parent's key,
  audience) before its refusals (`identity/routes.rs:4989-5085`), so a refused
  publish still changes what the next one sends.
- **rough** A failed RSS rebroadcast can never be retried: the item is marked
  before the draft is minted (`:7700`).
- **rough** Copying a book runs inline over someone else's content with no page
  or depth cap (`:7568-7633`); a big book times out half-copied.
- **rough** Thumbnails are cached immutable for a year even without `?v=`
  (`:8590`), and `js/player.js:64` asks without one, so "choose thumbnail" shows
  the old picture for a year. `/preview` sends no `Cache-Control` at all.
- **rough** The upload-progress endpoint returns every upload the account ever
  made, across personas, unpaginated (`:8323`, `ingest.rs:504-520`);
  `ingest_job` is never pruned.
- **rough** The bell's seen-watermark can still move backwards: the forward-only
  fix covered rooms and RSS but not `notifications_seen` (`:6889-6895`). A GET
  of notifications writes signed chain entries (`BELL_FIRST_SEEN`, `:3779`), on
  every wake of every tab (suspected duplicates).
- **rough** Search results are capped at 100 with `more: false` (`:2860-3292`);
  the narrow walk pages the whole journal for some picks.
- **rough** `book_takedown_handler` sniffs an error string for its status
  (`:4579`), which STYLE forbids; a rename refuses during a rollout but a
  rollout doesn't check for a rename (`:4526, 9436`).
- **rough** The "TEMPORARY… 2026-07-25" debug dump is still mounted, unbounded
  and not test-only (`:297-299, 9838-9874`).
- **rough** `ims_addressed_to` reads only the newest 200 inbox notices
  (`:1203`), so an old IM can vanish and "chat with them" makes a second one
  (suspected).
- **rough** Range requests decrypt and buffer the whole body for every seek
  (`ranged.rs:77-80`, suspected cost); report uploads probably hit axum's 2 MB
  default (`reports.rs:113`, suspected); commodity `units` is an unbounded
  BigInt string (suspected CPU).
- **rough** No route changes a password while signed in (suspected - only
  spare-key recovery reaches `set_password`).

**Background work and growth** (read)

- **rough** `attention::watch` and `webpush::deliver` are spawned outside
  `loops` (`lib.rs:868-869`), so a panic stops alerts or push for the process's
  life with nothing logged; push delivers one at a time behind a 64-slot channel
  that drops on lag at `debug`.
- **rough** `fold::drain` has no timeout: a panicking hook leaves `fold_now`
  callers waiting for an unrelated nudge (suspected).
- **rough** Tables that only grow: `sessions` (no sweep), `oauth_clients`,
  `ingest_job`. Maps that only grow: `PULSED`, `ASKED`, keyprefetch's three,
  `DRAWINGS_LOOKED_AT`, `IM_KEY_ASKS`, `renamings`, resync's `FINGERPRINTS`.
- **rough** Each live-stream socket recomputes the whole notification and chat
  badge chain on every wake, per tab (`identity/routes.rs:10660`);
  `followers_handler` reads up to 5,000 inbox rows and 100,000 askers to return
  two counts (`:5847, 5864`). `sync_handler` stacks a new detached sync on every
  click and clears the whole node's dark list (`:668-692`).
- **rough** Live sockets (`serve_room_live`, `serve_stream`) have no ping or
  idle timeout, so a half-open connection keeps a persona "here" in a room; the
  stream holds the persona's keys after a detach until the tab closes (suspected
  impact).

**For operators** (read)

- **rough** Bad config values are silent: `RINGTOME_PORT=abc` and
  `MAX_UPLOAD_BYTES=128MB` fall back to defaults, `TENANCY=Single` means Multi,
  while `ADMIN_PERSONA_ID` and `STARTER_CONTACTS` refuse to boot. Several knobs
  live outside `Config` (`RINGTOME_DEVICE`, `CACHE_MEMORY`, `ENVELOPE_KEY`,
  `MEDIA_THREADS`).
- **rough** Release builds log at debug by default (`lib.rs:1353`).
- **rough** The error vocabulary has no Conflict: a hand-rolled 409 without a
  catalog key (`auth/routes.rs:222-233`), slug "taken" as 400, a failed backup
  as 500, OAuth failures as 400, `RequestContext` as a bare tuple.
- **nit** The VAPID subject is hard-coded to horsedrawingtycoon.com for every
  node (`webpush.rs:38`). Display-name sign-in breaks when a stranger takes your
  display name. The MCP `post` tool logs a rejected 404 on every non-group read
  (`mcp/read.rs:358`).

## Protocol and sync

Beyond items 1 and 4-6 of _Fix first_ (read unless marked):

- **rough** Booleans in signed payloads have several encodings, and they
  disagree: `uint != 0` in `registry.rs` and `report.rs`, `uint == 1` in
  `roster.rs` and `fragment.rs` (so 2 is true in one place and false in
  another); the `GroupEntry` grant never checks its arity (`roster.rs:733-748`).
  "One value, exactly one accepted encoding" wants a strict `Reader::bool()`.
- **rough** Synced CHAT entries are never journaled (`net/sync.rs:1709-1713`),
  so a journal rebuild loses every room line that arrived by sync (suspected
  unintended - the comment says only inbox tiers).
- **rough** Several places ignore the chain's third element (instance): backfill
  lowers the watermark per (author, service) (`:1170`), "behind" is computed per
  (author, service) (`:2380-2384`), and comments, the proto README and GLOSSARY
  still describe a two-element chain id.
- **rough** The chase verdict is written on every exchange and read by nothing,
  with its labels wrong (equal fingerprints recorded as Behind;
  `frontier.rs:539-572`, `sync.rs:2425-2436`); its promised backoff doesn't
  exist.
- **rough** `MAX_FRONTIERS` (4096) can't fit in a 256 KiB frame, and `encode`
  doesn't check; a persona in a few hundred rooms across several devices gets
  every exchange rejected (`proto/src/sync.rs:43-47`).
- **rough** No idle timeout inside an exchange - only the 600-second wall clock
  (`net/sync.rs:2515`); `read_frame` treats any error on the length prefix as a
  clean end (`p2p.rs:665-669`, copied in deliver and fragment); fragment asks
  have no timeouts of their own, and room history drops everything collected on
  a clean EOF.
- **rough** No backoff for an offline sibling: a laptop off for a week warns on
  every anti-entropy pass until it's forgotten (`resync.rs:56, 356-359`).
  Serving records resolve one DHT lookup at a time (`sync.rs:3092-3105`), which
  STYLE names.
- **rough** Body downloads run inside the exchange's wall clock (`:2445`), and
  every inbound exchange spawns a dial-back body walk with no limit.
- **nit** `Crown::linearize` is O(N²) per author and runs on every ingest batch;
  `verify()` runs twice per entry. The identity ceiling counts resends.
  `head + 1` on a peer-claimed head overflows in debug builds (`sync.rs:523`).
  Revoke anchors aren't checked for duplicates. SQL built with `format!` in
  `endpoint_serves_any`.
- **rough** For a second implementer: the fragment wire table documents 6 of 25
  tags (`proto/src/fragment.rs:50-58`); `SignedServingRecord::decode` verifies
  while `SignedEntry::decode` doesn't; and `spec/test-vectors` has only
  entry-v0, drawing-v1 and pour-v1. Missing, in order: crown resolution vectors
  (forks, seals, self-retirement), negative vectors (encodings that MUST be
  refused), an entry with an instance, Hello layouts, member-proof preimages,
  serving records and fragment messages.

## Documents

**README** (read)

- **broken** Status lines say "nothing built" for built work: CRAWLING,
  CUSTOM_DOMAINS, MODERATION, RSS, SYNC_STATUS, STORES, HORSE_BASED_CURRENCIES
  and AUDIO; MIXTAPES says "nothing on screen yet" though the card and "play
  now" shipped. The plan headers say the same about GROUPS, UNLOCKS, AUDIO,
  STORES and HORSE_BASED_CURRENCIES (two of which contradict their own tables).
  EXPORT says import is "not yet" above its "Import (built 2026-10-09)" heading.
- **broken** `plans/PUBLISH.md` isn't listed. README, GODOT, DESKTOP, MOBILE and
  PROJECT_PLAN cite "_The Client Story_" and "_Phones: deferred, by design_",
  headers that no longer exist.
- **rough** The pitch (webrings, MIDI, bulletin boards, geocities pages) names
  things that don't exist and none of the apps that do; core idea #5 says
  private files never dedup (DEDUP built it), and #7 says trust is flow-computed
  (no flow code exists; it's per-contact bands). A stranger's agent repeats all
  of it.
- **rough** The README contradicts itself on public groups ("Proposed" and "all
  five slices done"); CHAT, NETWORK, GROUP_ROOMS, DRAWING, EPUB and EXPORT have
  no or stale status; the "delivery-shape trio" holds eight documents and MOBILE
  no longer disagrees with canon.
- **rough** The Workspace table leaves out `desktop/` (what people install),
  `server/`, `branding/`, `assets/`, `history/`, `node/harness`, `node/tools`,
  `node/migrations`, and still lists the finished `spike-tauri/`. COPY, HELP,
  AGENTS and CLAUDE aren't in the documents list.
- **rough** No prerequisites (rustup with `wasm32-wasip1`, just, Node, a C
  toolchain); `just ci` described as "ui-check + check + …" (no `check` since
  2026-11-05; `strings-check` missing); integration "boots two nodes" (five, in
  16 minutes, not three).
- **nit** "Tier 4S", "pre-4C", "M3" and the like are unexplained leftovers. The
  seven ideas start after ~290 lines of plan blurbs; a newcomer would be better
  served by the shape, the quickstart and a "start here" first.

**node/README.md** (read) - the stalest file.

- **broken** "HTTP surface (unstable, pre-4C)" names five route families and two
  reference files; there are 286 routes across 15 files, 140 of them in
  `lib.rs`, which isn't mentioned. PROJECT_PLAN says the API "is documented and
  versioned"; nothing documents it.
- **broken** The environment table lists 11 of ~45 variables, with debug-build
  defaults that contradict SERVER.md's, and describes `RINGTOME_ENVIRONMENT`
  wrongly.
- **rough** The data-directory layout leaves out `journals/`, `blobs/` and the
  key files; `apps/` is said to hold "notes, journal, wiki"; "serves the web
  client (eventually)"; two and four rig nodes in the same file.

**PROJECT_PLAN** (read)

- **broken** Project Structure points at `node/src/sync.rs` (now `net/sync.rs`),
  `node/src/store.rs` as "the data map" (now the App Store module; the data map
  is `record/store.rs`), and `main.rs` as the composition root (29 lines; it's
  `lib.rs`, and STYLE repeats the error).
- **rough** Canon never mentions HorseBucks, unlocks, MCP, crowd serving,
  hrseAmp or RSS, and doesn't say which plans are canon for what. The console
  section says "login still opens a single notes application". The tech stack
  says "retro-OS web client" two hundred lines above "the retro-OS desktop is
  struck". The desktop key lives "in the OS keychain"; there is no keychain
  code.

**Plans, NEXT_STEPS, GLOSSARY, the rulebooks** (read)

- **rough** NEXT_STEPS lists done work (bigint HorseBucks, capped registrations,
  the report flow, CSAM scanning, an mp3 browser) and keeps history against
  CLAUDE.md's rule (peeks and budgets "all built", "done (HISTORY)" narration);
  "idk defer defer" sits above a working APK; line references have rotted - use
  function names.
- **broken** GLOSSARY defines the abandoned groups design ("roster" and "invite
  tree" as planned); stale "(planned)" marks on built things; no entry for peek,
  fragment, twin, rebroadcast, shelf, holder, memo, notebook, bucket, unlock,
  dial, takedown, slug, or the app-name map (hrseWriter = `notes`, hrseFiles =
  `lost-found`, hrseNeighbors = `people`, hrseNags = `notifications`).
- **rough** AGENTS.md is two months behind CLAUDE.md (no Two names, plans/, gate
  tiers, `just format`, CI watching); CLAUDE.md's own testing rules are three
  dated layers overriding each other, and the first one's "green locally is
  green on the action" is false today (_Fix first_ 18).
- **rough** SERVER.md leaves out `RINGTOME_ENVELOPE_KEY` (node/README says to
  set it for anything restored from backup; SERVER.md only says back up the
  directory) and `STARTER_CONTACTS`; SERVER.md and `supervisor/README.md` are
  two slightly different install manuals.
- **rough** `proto/README.md` tours 5 of 13 modules - not crown, sync, deliver,
  fragment, roster - the ones a second implementer needs most.
- **nit** MARQUEE.md points at `~/code/marqueemarkup`. REFACTOR's "idle-node CPU
  is still unexplained" predates all nine CACHE stages and names suspects since
  replaced; worth a re-measure before trusting it. Its "Storage read visibility"
  is an `##` among `###`s.

## Code a newcomer trips on

- **rough** (read) `identity/routes.rs` is 10,970 lines and ~168 handlers, with
  business logic other modules call as `crate::identity::routes::…` (the publish
  pipeline, a fold leg, a background backfill). STYLE says handlers are thin and
  live in `module/routes.rs`. A split by area - identity proper, chat, feed,
  notifications, push, publication, annotations, shares, people, sync status,
  private store, docs, media, organizers, stream - falls out along existing line
  ranges. `RoomItem` is built literally five times in `rooms_handler`.
- **rough** (read) Doc comments merged onto the wrong item, as a pattern: two
  `///` blocks run together and the first describes the second's item - in
  `crown.rs:537-546`, `deliver.rs:472-503`, about eight places in `net/sync.rs`,
  `resync.rs`, `frontier.rs`, `imaol.rs`, `identity.rs:670`,
  `annotations.rs:670`, and a dozen in `identity/routes.rs` (3380-3401,
  4013-4039, 10348 and others). rustdoc and IDE hovers show the wrong contract;
  a conventions test could catch it.
- **rough** (read) Stale "where the build used to be" comments, which STYLE
  calls bugs: milestones (M1-M4, "4S lands") in proto, identity and
  `record/store.rs` (whose module-wide `#![allow(dead_code)]` rests on one); "v1
  nodes always hold full chains"; "encode always writes arity 5" (it writes 12);
  "presets::Minimal, no relays" (release uses N0 and Mainline); "loops are
  registered in main.rs"; animated images "not supported yet" though they go
  down the video lane; `admission.rs`'s "four bounds" (three); a test named
  `the_starters_are_the_two` asserting three.
- **rough** (read) Giant functions: `bank::catch_up_now` 647 lines,
  `books::rollout` 526, `serve_stream` 472, `amp::library_handler` 357 (a
  handler), `chat::say` 306 with 11 positional parameters. In the client,
  `DrawingSurface`, `AmpApp`, `Room` and `PostEntryBody` run 1,300-1,700 lines
  each; `Room` holds the socket, poll, seen-marker, uploads, edit, delete and
  moderation in one closure. None is in REFACTOR.md.
- **nit** (read) Dead exports in the client (`SETTINGS_MENU_KEY`,
  `notebookHref`, `soundOn`, `DRAWING_FORMAT`, `strokesOn`, `TAG_SCOPES`,
  `WIRE_VALUE_MAX_BYTES`). Table names built at runtime in `score.rs:523`,
  hiding three tables from the conventions test. Two route conventions (POST
  verbs in roster, PUT/DELETE elsewhere) and four overlapping prefixes
  (`/api/identity`, `/api/id`, `/api/node`, `/api/groups`). Framing code written
  three times. The proto calls itself "sync protocol v1" while the ALPN is
  `ringtome/sync/0`.

## Tooling, tests and CI

- **rough** (read) 34 integration claims turn a failed cross-node request into
  "pending" (`if (status !== 200) this.skip()`); `budgets.cjs:73` has been
  pending in every CI run checked, so it hasn't run in recent memory. A skip
  should mean the rig lacks a host, never that a request failed.
- **rough** (read) 364 fixed sleeps in integration tests, unscaled by
  `RINGTOME_TEST_SETTLE_SCALE` - the likeliest CI-only flakes. A standing flake:
  "reports a post with a picture… moderator whose node has never seen it" (0 of
  5).
- **rough** (read) CI takes 17-41 minutes: 16 of mocha, plus a separate 4-minute
  `cargo build` inside `just integration` after the test compile. ci.yml's
  header is stale and its UI build step duplicates `just ci`'s. Nothing compiles
  `desktop/` on push except the iOS simulator build (up to 78 minutes on every
  push while `IOS_ON_PUSH=true` - worth deciding whether that stretch is over).
  `format-check` isn't gated though the tree is clean.
- **rough** (read) `mainline-smoke` depends on the machine-wide `kill`
  (`node/justfile:759`), against the justfile's own comments and CLAUDE.md.
- **rough** (read) `just --list` shows a stray last comment line for ~18 recipes
  (`lint  # than a silence.`, `clean  # matters.`); the rig's environment is
  copy-pasted five times (which is how echo's PID file got missed); esbuild
  flags are spelled 19 times plus an unused third copy in `package.json`;
  `start-three` and `start-n 3` use different data directories though the
  comment says they're the same.
- **rough** (read) No Node version contract (no `.nvmrc`, no `engines`; CI 24,
  nvm 25 locally, which warns in `ui-check`). License metadata disagrees: AGPL
  in LICENSE.md, MIT in `Cargo.toml`, ISC in `node/js/package.json`.
- **rough** (read) `node/harness/` (45 probes) has no README and nothing
  installs its dependencies. `just scratch`'s 120-second health wait gives up on
  a cold build while the build carries on (live).
- **rough** (read) 20 open Dependabot alerts (2 critical, `cross-spawn`,
  dev-only) with no `dependabot.yml` and no PR ever opened; `spike-tauri` and
  `video-ingest` add noise. `spike-tauri/` is finished and could move to
  `history/`.
- **nit** (read) Seven bare `#[ignore]`s without a reason; the pure tests run
  twice per CI run and live under `integration/`; eslint doesn't cover
  `integration`, `harness` or `tools`; `/tmp` logs aren't scoped per checkout;
  `ui-check` overwrites the dev bundle with a minified one; 138 MB of tracked
  sample media, including an unreferenced 36 MB `buck-twenty-aac.mp4`.
- **nit** (read) `.claude/settings.local.json` (untracked) allowlists
  `pkill -f 'target/debug/ringtome'` and `python3 -`, against CLAUDE.md and the
  no-drive-by-python rule.

## What wasn't covered

- **The app, live:** hrseFiles, hrseAmp, Horse's RSS, groups, moderation and
  reports, the block list, a real export or import, bringing a persona to a
  second computer, picture uploads, colorways, a second persona, chats for two,
  editing or deleting a published post, Wordaga played through, keyboard-only
  and screen-reader use, real touch, and the desktop and Android shells.
- **The client, read:** drawing and editor internals, the player, most of
  `persona.js`'s recovery and farewell flows, server settings, moderation and
  reports, the service worker and push, OAuth consent, and the `pure/` modules
  (treated as tested).
- **The node, read:** notifications, inbox, fanout, annotations, search,
  speculative, syncstatus, the record layer's documents, imaol and private
  internals, epub and the media decoders, `db.rs`, migrations SQL; in sync,
  `subscriptions`, `unfurl`, `race`, `demand`, `bodies`; in proto, most payload
  codecs, `report`, `pow`, the roster fold.
- **Words:** strings in place (truncation, odd placeholders, plurals beyond "1
  lines"), the desktop and Android shells, the Marquee help, sticker, commodity
  and colorway names.
- **Documents:** HISTORY.md's content, every claim inside every plan's body,
  LINUX.md's steps, node/migrations and video-ingest READMEs.
