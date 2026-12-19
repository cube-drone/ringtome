# ringtome-node

The connector node: an always-on(ish) Rust server that joins the p2p network,
agents identities on behalf of its users, stores their signed chains, and serves
the web client (the Preact app in `js/`) from the same port. One binary;
hosted-multi-tenant vs. personal-desktop is configuration, not a fork, and the
desktop app (`desktop/`) links the same node in rather than assembling its own.

## Running

```sh
cargo run --bin ringtome                 # dev defaults: 127.0.0.1:5281, ./data, discovery off
RINGTOME_PORT=8080 cargo run --bin ringtome
./target/debug/ringtome inspect <hex-or-file>   # decode + verify any signed entry, then exit
```

## Environment variables

The ones development touches, with a **debug build's** defaults. A release build
differs (it is `prod` unless told otherwise, for one), and
[SERVER.md](../SERVER.md)'s _Settings_ is the full list an operator reads.

| variable                        | default       | meaning                                                                                                                                                                                                                                                                                                                        |
| ------------------------------- | ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `RINGTOME_PORT`                 | `5281`        | HTTP listen port.                                                                                                                                                                                                                                                                                                              |
| `RINGTOME_BIND_ADDRESS`         | `127.0.0.1`   | HTTP bind address. Hosted nodes set `0.0.0.0`; desktop mode stays loopback.                                                                                                                                                                                                                                                    |
| `RINGTOME_DATA_DIRECTORY`       | `./data`      | Where everything lives (see layout below).                                                                                                                                                                                                                                                                                     |
| `RINGTOME_ENVIRONMENT`          | `dev`         | `dev` or `prod`. A `dev` node serves the UI from the source tree, so its bundles reload as they rebuild; `prod` serves the copy baked into the binary. A debug build defaults to `dev`, a release build to `prod`.                                                                                                             |
| `RINGTOME_TENANCY`              | `multi`       | `multi` (hosted: many accounts behind logins) or `single` (personal desktop: the OS user is the tenant).                                                                                                                                                                                                                       |
| `RINGTOME_DISCOVERY`            | _(off)_       | `off`, `local:<path>` (shared-folder DHT simulation, for tests/LAN), or `mainline` (real DHT + iroh relays via the `N0` preset). Also selects the iroh preset.                                                                                                                                                                 |
| `RINGTOME_ENVELOPE_KEY`         | _(generated)_ | 64 hex chars (32 bytes). Envelope key for private keys at rest. If unset, generated on first boot and persisted to `data/envelope.key` (0600). Set it explicitly for anything you'd restore from backup.                                                                                                                       |
| `RINGTOME_LOCAL_TEST`           | _(off)_       | **DANGEROUS.** `1`/`true` arms local-integration-test mode: raw SQL passthrough over HTTP, the `/test/unplug` transport gate (a node that refuses its peers while looking healthy), rate limiting off, no first-account admin bootstrap, minimal-parameter (weak, fast) Argon2, `/rebuild` exposed. Never on a reachable node. |
| `RINGTOME_MAX_OPEN_DATABASES`   | `128`         | How many per-user databases stay open at once. A miss is a per-file act (key unseal, decrypt, migration check, journal attach), so a node holding more personas than this thrashes. Really a file-descriptor budget: ~4 per open database (main, WAL, shm, journal), so 128 ≈ 512 fds — leave headroom for sockets.            |
| `RINGTOME_SYNC_DEBOUNCE_MS`     | `3000`        | Eager push: how long a changed identity sits quiet before its peers get an unprompted exchange (change detection ticks every ~2s, so the write-to-peer floor is ~tick + debounce + tick).                                                                                                                                      |
| `RINGTOME_RESYNC_INTERVAL_SECS` | `300`         | Anti-entropy cadence: every interval, each identity with peers exchanges with up to 3 random peers, dirty or not. The immediate first pass is the boot catch-up.                                                                                                                                                               |

## Data directory layout

```
data/
├── node.db            # node-level state: accounts, sessions, identities, peers, the memos
├── envelope.key       # the at-rest encryption key (unless RINGTOME_ENVELOPE_KEY is set)
├── keys/              # envelope-encrypted private keys, one file per key
│   ├── <pubkey>.key   #   identity root/leaf keys
│   └── node_iroh.key  #   the node's iroh transport key
├── users/
│   └── <root>.db      # per-identity DB: the entries log (source of truth) + materialized views
├── journals/
│   └── <root>.jnl     # each per-identity DB's append-only journal of entries, beside it
├── blobs/             # the content-addressed store: pictures, sounds, video, document bodies
├── backups/           # the node's own backups (backup.rs)
├── exports/           # a persona's export, being made or waiting to download
├── imports/           # an import, being read in
└── epubs/             # built ePubs, a cache rebuilt on demand
```

Everything in `users/*.db` outside the `entries` table is a disposable
projection, rebuildable by replaying the log. `node.db`, the key files, the
journals and the blobs are what a backup must carry (SERVER.md's _Backups_).

**Migrations:** every schema change is a new numbered rung under
`migrations/node/` or `migrations/user/`, climbed in place when a database
opens. Released rungs are frozen. How to write one:
[`migrations/README.md`](migrations/README.md). (Before 0.1.0, changes were
squashed into one file and dev data was deleted instead. That ended with the
first release.)

## Testing

```sh
cargo test                    # unit tests (workspace)
just test-unit                # same, via the justfile
just integration              # build, boot FIVE throwaway nodes (three on a shared
                              # local-DHT dir, one dark, one echo), run the mocha suite
                              # in node/integration/, tear down
just ui-check                 # rebuild the JS/CSS bundles + eslint (esbuild can't tell a
                              # typo from a browser global; no-undef is the gate that can -
                              # js/eslint.config.js) + the UI's pure-module tests: no
                              # browser, no node, ~2s
just ci                       # toolchain-check + ui-check + strings-check +
                              # format-check + clippy + unit + integration
just mainline-smoke           # the mainline field test: two nodes on the REAL public DHT +
                              # n0 relays/DNS (networked, on-demand only; also runs as the
                              # dispatch-only "Mainline smoke" GitHub action)
```

The integration suite talks to real nodes over real HTTP (and real iroh QUIC for
the multi-node tests). Multi-node tests skip themselves if
`RINGTOME_TEST_HOST_B` / `_C` are absent. The one exception is `test/pure/`:
pure-logic tests over the UI's browser-free modules, which need no node at all -
they run in the full suite like everything else, and on their own in seconds via
`just ui-check`.

### Simulating a partition

The rig's five nodes are shared by every spec, so a test cannot kill one to make
it unreachable - the next forty files need it up. `/test/unplug` makes a node
**refuse iroh connections while its HTTP surface stays healthy**, per protocol
and per direction, which is a partition for every purpose a test has. From a
spec, always through the helper:

```js
const { withUnplugged } = require("./unplug.cjs");

await withUnplugged([HOST_B, HOST_C], async () => { /* B and C are dead to the network */ });
await withUnplugged([HOST_B], fn, { alpns: ["blob"] });          // bodies only; sync still runs
await withUnplugged([HOST_B], fn, { direction: "inbound" });     // an asymmetric partition
```

`integration/roothooks.cjs` re-plugs anything a spec left unplugged after every
test, so a spec that dies mid-partition cannot poison the ones after it. The
gate is armed only in local-test mode and refuses to arm outside it;
`src/net/p2p.rs` (`Unplugged`) carries the design and the safety argument, and
`integration/test/unplugged.cjs` proves it stops real traffic.

What it does **not** do: kill a process. Cold start, WAL replay and iroh
rebinding on a fresh UDP port need a node that actually restarts -
`test/mainline.cjs` is the shape for that (it spawns and restarts its own, on
the band's spare lane).

## Code conventions

**Data access:** cross-module reads/writes go through the owning module's public
functions; raw SQL naming a table lives only in that table's owner (enforced by
`tests/conventions.rs` - the architecture cop). The `entries` table is protocol
law: rows appear only via `imaol::append` (local authorship) or the sync gate
(validated arrival).

**UI layout (`js/`):** the same shape as `src/` - flat modules, with a directory
only where one concept outgrew one file, so `x.js` + a sibling `x/` reads the
way `net.rs` + `net/` does. The directories are `pure/` (below), `mirror.js` +
`mirror/` (the Dexie mirror: the stream and handle, plus `prefs` and
`doccache`), `doc/` (the document machinery every document app composes:
session, editor, reader, tree, address, crosslink, annotations, upload,
completions, turbolinks, livemarquee, docapp), and `apps/` (the app surfaces,
one file per app - `pure/apps.js` is the registry that names them). Everything
else stays flat: `index.js` is the composition root and `net.js` is the only
HTTP client. No barrel files: a directory re-exports nothing, so you import the
file you want.

**`pure/` is the UI's conformance boundary** - the client-side echo of
`ringtome-proto`. Everything in it is values-in, values-out: no browser API, no
mirror, no fetch, and no import from outside `pure/`. That is where the rules
live, which is why it holds the app registry, the cozy-address rules, the tree
walks, the divergence lookout, the keepalive cap, the claimed-date arithmetic
and Swatch time. It mirrors `integration/test/pure/` file for file -
`js/pure/x.js` is interrogated by `test/pure/x.cjs`, with nothing booted, in
about a second via `just ui-check` - so membership is self-evident on both sides
rather than listed anywhere. **Growing it is the point:** logic that can be a
value-in, value-out function belongs in a file that is one.

`integration/test/pure/conventions.cjs` enforces all of the above - `pure/`'s
three rules, an acyclic import graph, no app importing another app, one owner
each for `fetch` and `Dexie`, no dead CSS, and no colour literal outside
`tokens.css`. **An app is one file until it needs two**, then it becomes
`apps/journal.js` + `apps/journal/`.

## HTTP surface

About 350 routes, each registered beside what it serves: `lib.rs` builds the
router, holds the 140 that belong to no module of their own, and merges each
module's `router()` (`auth`, `identity`, `roster`, `moderation`, `reports` and
the rest). Nothing documents them yet, and they carry no version: the code is
the reference. The MCP door (`/mcp`, `src/mcp.rs`) is the one surface written up
for outside callers, in `src/mcp/guide.md`.
