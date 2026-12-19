# Running a Ringtome server node

**Horse Drawing Tycoon 2** is the app people install; underneath, every copy
runs a **Ringtome** node. This page is for running one on a server instead - a
node other people's apps and browsers can reach, or one you keep online for
yourself (see README's _Two names_).

Each release on GitHub carries two kinds of download, and it is worth knowing
which is which:

| file                                                                             | what it is                                                                                                                                       |
| -------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| `Horse Drawing Tycoon 2_…` (`.dmg`, `.exe`, `.msi`, `.AppImage`, `.deb`, `.rpm`) | the **desktop app**: a window, a tray, updates itself                                                                                            |
| `ringtome-server-<version>-<name>-linux-<arch>.tar.gz`                           | the **server node** for a Linux host, no window: `ringtome` (the node) and `ringtome-supervisor` (which keeps it running, updated and backed up) |

The server node also ships as a container image:
`ghcr.io/cube-drone/ringtome:<version>` (and `:latest`), for `linux/amd64` and
`linux/arm64`.

On a Linux desktop of your own, for yourself alone, the tarball and its
supervisor are also the best way to run the app: see [LINUX.md](LINUX.md).

## Checking what you downloaded

Every server tarball is signed with the same key that signs the desktop app's
updates, and each release carries `server-latest.json` - the version, and for
each architecture the tarball's URL, signature and sha256 - at a fixed address
that always names the newest release:
`https://github.com/cube-drone/ringtome/releases/latest/download/server-latest.json`.

To check a tarball by hand with
[minisign](https://jedisct1.github.io/minisign/): the `.sig` beside it is the
signature, base64-wrapped.

```sh
base64 -d ringtome-server-…-linux-x86_64.tar.gz.sig > tarball.minisig
minisign -V -P RWS8OTS+AgxV50ecE3P4OKhhLRQrosZc08PVRsF6mcQjK3wWIM9LzRgx \
  -m ringtome-server-…-linux-x86_64.tar.gz -x tarball.minisig
```

The container image is signed keylessly with
[cosign](https://docs.sigstore.dev/): the signature says it was built by this
repository's release workflow at a release tag, with no key to trust but
GitHub's.

```sh
cosign verify ghcr.io/cube-drone/ringtome:<version> \
  --certificate-identity-regexp '^https://github.com/cube-drone/ringtome/\.github/workflows/release\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

## Which to use

**The container**, if you already deploy with Docker or anything that runs OCI
images - updating it is your container tooling's job. **The supervisor**, if you
want a node that keeps itself up to date and backed up on a plain Linux host.
**The binary alone**, if you would rather do all of that yourself. The tarball
needs nothing but a Linux with glibc 2.28 or newer (RHEL 8, Debian 10, Ubuntu
20.04 and everything after), on x86_64 or aarch64.

## The container

```sh
docker run -d --name ringtome \
  -p 5281:5281/tcp -p 5282:5282/udp \
  -v ringtome-data:/data \
  -e RINGTOME_PUBLIC_URL=https://node.example.com \
  ghcr.io/cube-drone/ringtome:latest
```

The image is `distroless`, runs as a non-root user (uid 65532), and sets its
defaults out loud (see the table below): production mode, the public network,
HTTP on 5281, peer-to-peer on 5282/udp, data in `/data`.

## The binary

```sh
tar xzf ringtome-server-*-linux-x86_64.tar.gz
RINGTOME_BIND_ADDRESS=0.0.0.0 RINGTOME_DATA_DIRECTORY=/var/lib/ringtome \
  RINGTOME_P2P_PORT=5282 RINGTOME_PUBLIC_URL=https://node.example.com \
  ./ringtome
```

A release binary is a production node on the public network by default.
Supervise it the way you supervise anything else (a systemd unit,
`Restart=always`) - or let the supervisor do it.

## The supervisor

`ringtome-supervisor` is a small program that runs the node as its child and
does the three things a node on a server needs and systemd cannot know how to
do:

- **keeps it running**: restarts the node when it exits, waiting a little longer
  after each quick crash (up to a minute);
- **keeps it current**: checks `server-latest.json` hourly, and installs a newer
  release only after checking its sha256 **and** its signature against the
  release key built into the supervisor;
- **keeps it safe to update**: backs the node up before each update, starts the
  new version, and waits for it to answer `/health` and stay healthy for a
  minute. If it doesn't, the supervisor **rolls back** - the previous binary
  _and_ the backup, since nothing migrates down - and never tries that version
  again. A newer release is tried, since it may be the fix.

The backup before an update is taken live through the node's own backup
endpoint, so the node only stops for the swap; if the node won't answer, it is
stopped and its data directory archived directly. No backup, no update - unless
you turn backups off (below). A restore moves the data directory's contents
aside into `.rollback-<time>` first, and removes that once the restored node is
healthy.

The supervisor does not update itself. It is meant to change rarely; replace it
by hand from a newer tarball when a release says to.

```ini
# /etc/systemd/system/ringtome.service
[Unit]
Description=Ringtome server node
After=network-online.target
Wants=network-online.target

[Service]
User=ringtome
WorkingDirectory=/var/lib/ringtome
ExecStart=/opt/ringtome/ringtome-supervisor
Environment=RINGTOME_BIND_ADDRESS=0.0.0.0
Environment=RINGTOME_P2P_PORT=5282
Environment=RINGTOME_PUBLIC_URL=https://node.example.com
Restart=always
# Long enough for the node's own grace period (RINGTOME_STOP_GRACE_SECONDS).
TimeoutStopSec=45

[Install]
WantedBy=multi-user.target
```

With that unit, the node's data is `/var/lib/ringtome/data`, installed versions
and the state file are in `/var/lib/ringtome/ringtome-supervisor/`, and backups
go to `/var/lib/ringtome/ringtome-supervisor/backups/`. On first start the
supervisor adopts the `ringtome` it was unpacked beside, so the node you checked
is the one that runs; after that it downloads its own. Everything the node reads
from the environment is passed through, so configure the node here exactly as
you would without the supervisor. `state.json` says what is running, what ran
before, and what was skipped; `node.pid` holds the node's process id.

## HTTPS is required - and it is yours

The node speaks plain HTTP. Put your own HTTPS proxy in front of it (Caddy,
nginx, Traefik, your platform's load balancer). This is not optional: browsers
only allow notifications, service workers and the rest of what the app needs on
a secure origin, so a node served over plain HTTP from anywhere but `localhost`
quietly loses features. Set `RINGTOME_PUBLIC_URL` to the HTTPS address people
use, so the links the node mints point there - and so AI assistants can connect:
claude.ai, ChatGPT and the rest sign in through the node's OAuth, which names
this address as itself, and they refuse a plain-HTTP one.

Whatever you put in front, it owes the node five things:

- **The visitor's address in `X-Forwarded-For`.** Behind a proxy on the same
  machine, every request reaches the node from loopback, and the node treats a
  loopback request with no forwarding header (`X-Forwarded-For`, `X-Real-IP` or
  `Forwarded`) as its operator, with no rate limits. A proxy that drops them
  lifts the limits for everyone. The node rate-limits by the address the _last_
  proxy appended, never by what the visitor wrote at the start of the header; if
  more than one proxy stands in front of the node, say how many with
  `RINGTOME_PROXY_HOPS` (below).
- **WebSockets.** Live rooms and the app's live updates are WebSocket
  connections, and they stay open for as long as the page does.
- **No upload limit of its own**, or one above `RINGTOME_MAX_UPLOAD_BYTES`. The
  node enforces its own.
- **The `Host` header the visitor asked for.**
- **`X-Forwarded-Proto: https`** when the visitor came over HTTPS. The node
  marks the sign-in cookie `Secure` only when it hears this, so that a node on
  plain HTTP (localhost, a LAN name) still keeps its sign-ins. Caddy sends it
  unasked; nginx needs the line in the example below.

If the proxy runs on the same machine, publish the node's HTTP port to loopback
only (`-p 127.0.0.1:5281:5281/tcp` for the container, or the default
`RINGTOME_BIND_ADDRESS` for the binary), so nobody reaches it around the proxy
over plain HTTP.

### On a server of your own: Caddy

The shortest way there. Caddy gets a Let's Encrypt certificate for every name in
its configuration, renews it and redirects plain HTTP, and it does all four of
the above by default. Point the name's DNS at the server, open ports 80 and 443,
install Caddy from your distribution, and make `/etc/caddy/Caddyfile`:

```
node.example.com {
	reverse_proxy 127.0.0.1:5281
}
```

Then `systemctl reload caddy`. The first visit may take a few seconds while the
certificate is issued.

### On a server of your own: nginx and certbot

nginx needs WebSockets, the upload limit and the forwarded address spelled out:

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 80;
    server_name node.example.com;

    client_max_body_size 0;   # the node enforces its own limit
    proxy_read_timeout 1h;    # live rooms and live updates stay open

    location / {
        proxy_pass http://127.0.0.1:5281;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
    }
}
```

Then `certbot --nginx -d node.example.com`, which adds the certificate, the port
443 listener and the redirect to this block. certbot's timer renews it.

### Behind a CDN

A CDN (BunnyCDN, Cloudflare and the like) can hold the certificate instead, and
reach the node over plain HTTP. Then:

- turn on its WebSocket support, if it's a switch;
- have it **respect the node's `Cache-Control`**, and nothing more. Every answer
  says who may keep it: what is the same for everyone (a stranger's view of a
  shelf, the front page, published pages, media, the app's own files) says
  `public` with an `s-maxage`; what was answered for a signed-in reader says
  `private`; an answer that sets a cookie says `no-store`; `/health` says
  `no-store`, and anything else says `no-cache`. Don't vary on cookies, and
  don't override the node's lifetimes;
- **put the whole query string in the cache key** (BunnyCDN: Vary Cache → URL
  Query String, with no list of parameters). Filters and "load more" pages are
  query parameters: a CDN that ignores them answers every page with the first;
- set `RINGTOME_PUBLIC_URL` to the CDN's address, not the origin's;
- count the CDN as a proxy: with the CDN in front of your own nginx, set
  `RINGTOME_PROXY_HOPS=2` (and one more for every gateway between them). Left at
  1, every visitor arriving through one CDN edge shares that edge's address and
  one set of rate limits. Caddy replaces the header it was sent unless the CDN's
  addresses are in its `trusted_proxies`, so behind Caddy either list them there
  and count 2, or leave it at 1 and accept the shared limits;
- keep the origin from being reached except through the CDN where you can (a
  firewall allowing only the CDN's addresses), since anyone reaching it directly
  does so over plain HTTP;
- **turn on its child sexual abuse material scanning** (Bunny's Upload Scanning,
  Cloudflare's CSAM scanning tool, or your CDN's equivalent) if you take reports
  from strangers yourself, let your users take reports from strangers, or let
  people you don't know make accounts. Each of those lets someone you can't
  vouch for put a picture on your disk. The scan checks it against known
  material before it reaches you (_Reports_, below).

### People's own domains

Any persona on your node can claim a domain of its own (`cube-drone.com`) in its
profile settings and prove it with a DNS TXT record, which puts the domain on
its profile with a ✓. Every node showing the claim checks it itself, about
daily. For a persona belonging to one of your node's administrators
(`node_admin`), and for now only theirs, the node also serves the domain as that
persona's website: their page at `/`, their posts at their paths, their feed at
`/feed.xml`. It's a reading site: no one signs in on it, and it sets no cookie.
Custom domains are on unless you set `RINGTOME_CUSTOM_DOMAINS=off`, and cost
nothing until a domain points at you.

The node knows which domains it serves; getting each one to it, with a
certificate, is the front's job:

- **forward the `Host` header** the reader asked for. A front that sends every
  request on under the origin's name (BunnyCDN: Forward Host Header, off by
  default) leaves the node unable to tell `cube-drone.com` from your own
  address;
- **send the domain to the node at your origin too**. A web server in front of
  the node picks a site by that same `Host` header, so add the domain to the
  node's `server_name` (nginx) or site address (Caddy). Retire whatever that
  server answered for it before, such as an old blog's site block or an
  HTTP-to-HTTPS redirect, which loops behind a CDN that pulls over plain HTTP;
- **keep the cache apart by hostname** (BunnyCDN: Vary Cache → Requested
  Hostname), or `cube-drone.com/` can be answered from your own front page's
  cached copy;
- **add the domain and its certificate**. Behind BunnyCDN, add the hostname to
  the pull zone and press its free certificate; Caddy and certbot need the
  domain named as well. `GET /api/node/domains` lists the domains the node
  serves now.

Set `RINGTOME_DOMAINS_TARGET` to the hostname people should point their domain
at - behind BunnyCDN, the pull zone's `*.b-cdn.net` name - and the settings page
shows them the CNAME record to make. A bare domain (`cube-drone.com`, not
`www.cube-drone.com`) needs a DNS provider that flattens CNAMEs; Bunny DNS does.

The node asks DNS afresh on every check, but your server's own resolver may
remember a "no such record" from before the TXT record was added, for as long as
the zone's negative TTL (a day, on Bunny DNS). If "check now" keeps finding no
record that `dig TXT _ringtome.<domain> @1.1.1.1` shows, run the same `dig`
without `@1.1.1.1` on the server; if that comes back empty, clear the resolver's
cache (`resolvectl flush-caches` under systemd-resolved).

A domain becomes the persona's address everywhere - the address search engines
are given and "copy link" hands out, on every node - once the node's
`/.well-known/ringtome` answers there, which each node checks about daily.

## The peer-to-peer port

Nodes talk to each other over QUIC, which is UDP. Publish or open
`RINGTOME_P2P_PORT` (the image uses 5282) so other nodes can connect directly.
Without it the node still works - it reaches peers through iroh's relays - but
every connection takes the long way round. On a plain Linux host,
`--network host` for the container is the simplest way to get direct
connections.

## The data directory is the node's identity

`RINGTOME_DATA_DIRECTORY` (`/data` in the image) holds the databases **and the
keys that decrypt them and identify the node**. Lose it and the node, and
everyone's accounts on it, are gone; copy it and you have copied the node. Back
it up, and keep the backup as private as you keep the server.

## Server settings

An account holding `node_admin` - the first account made on a server - sees
every page under **server settings**, the last section of hrseSettings (an app
of its own, hrseServer, until 2026-11-11; everyone else sees only its Network
page). Among them:

- **Registration**: who may make an account here. `open` (anyone who reaches the
  node, rate-limited per address - a fresh server's default), `password`
  (sign-up asks for a password you choose and share by hand), or `closed`. Below
  it, on the same page:
  - **Limits** - the most accounts this node holds, and a disk-use percentage
    (of the disk under the data directory) past which it takes no more sign-ups.
    Each is empty for no limit; the page shows where the node stands against
    both.
  - **Sign-up group** - a group every persona made here joins, whatever the
    sign-up mode. Found the group first (People, Groups tab), public or private,
    with one of your own personas on this server; then choose it here. That
    persona sends each newcomer's invite and the newcomer's persona takes it up,
    so they're members like anyone invited, and can leave like anyone. The
    sign-up form says "Everyone who joins this server automatically joins
    <group>" before anyone signs up. Personas that were here before, or that
    came from another computer, aren't added. If the persona you chose stops
    owning the group, nobody new joins until you choose another owner; the page
    says so.
  - **Starter Friends** - people every persona made here starts out knowing,
    with the dials you choose (low trust, medium interest, low shares unless you
    say otherwise), beside the app's own starters. Paste a page's link or an
    address. Taking somebody off the list changes nobody who already began with
    them.
- **Backups**: make a backup and watch it go, and download the ones already made
  (below). Restoring is not in the app yet.

An administrator also sees a police-car button ("their account here") in the top
right corner of the page of any persona this server hosts. It leads to that
account's page in the server settings, which lists every persona the account
manages, with what each would cost to move and would free to evict. From there:

- **Switch off signing in** signs the account out everywhere and shuts every way
  back in: its password, its API keys and its spare keys. Its personas stay
  hosted and go on as they were. Switching it back on gives everything back, API
  keys included.
- **Evict this account** removes the account and takes every persona it manages
  off this server. Nothing is signed or sent: a persona that other computers
  hold goes on there, and what this server held of it becomes an ordinary copy,
  cleared once nobody here follows it. A persona that lived only here is gone,
  except for the copies its followers keep and its spare key.

Neither is offered on your own account or another administrator's: take away
their `node_admin` first.

People can also delete themselves (2026-11-01): **delete me**, at the bottom of
hrseSettings, deletes a persona or the whole account from this server, after
asking for the password again. It is an eviction they do to themselves, with one
difference: each persona's key here is retired, a signed statement its other
computers hear, and the key file is destroyed. An administrator's own account
can't be deleted that way, as it can't be evicted.

### Front Matter: your terms and privacy policy

Everyone who signs up here agrees to the Terms of Service, the Privacy Policy
and the License, at `/tos`, `/privacy` and `/eula` on this server. Each page
shows the application's own words, then the terms every server starts with -
both built into the release - and then your additions, if you've made any.

**Front Matter** in the server settings is where you make them. Its "write it in
hrseWriter" opens a private note of yours, in a notebook called `front-matter`;
the page lists what you might put there - who runs the server and how to reach
you, your house rules, your logs and how long you keep them, whatever sits in
front of the server (a CDN, a proxy). The note's **publish to this server** adds
it to the page as it stands. Your additions come after everything else and can't
take anything away from it, and every version you publish stays listed at the
end of the page, dated, as a diff of the one before.

### Moderation: what your server refuses

Anyone can keep a public moderation list - people and servers to block or warn
about, each with a reason - and anyone can tick someone else as trusted to
moderate for them, taking that person's list as their own. Every persona made on
a server starts out trusting the official Horse Drawing Tycoon 2 persona's list,
and can untick it.

On your server, your lists are the server's. Whatever an administrator's
personas block - on their own list, or from the lists they take - the server
refuses: it won't sync, fetch or pass on that persona, it clears off what it
already held of them (their mirror, their posts in everyone's feeds), and it
won't connect to a blocked server at all. Warnings stay personal. The server's
own users are never refused this way - remove the account instead. Lifting a
block stops the refusal; anything cleared comes back only by being fetched
again. Find it all under **content control** in hrseSettings.

### Reports

People can report a post to the people they trust to moderate for them. A report
reaches a moderator only if both sides opted in: you turn on **Allow Users to
Accept Reports** (hrseSettings, _server settings_, _Moderation_), and the
moderator turns on **Accept Reports** in their own content control. Everything
else bounces, and the reporter is told so. By default a moderator hears only
from people they trust; taking reports from strangers is their own second
switch, into a pool you bound (500 per person unless you change it, oldest
dropped first). Reports stay in this server's database, never on anyone's
chains, and are kept 90 days unless you change it.

A report carries the post as its author signed it. Its words and pictures follow
over this server's public address (`RINGTOME_PUBLIC_URL`), never peer to peer:
without a public address, reports arrive as words only. **If you allow reports,
put an upload-scanning layer in front of your server first** - Bunny's Upload
Scanning, Cloudflare's CSAM scanning tool, or another that checks uploads for
known child sexual abuse material before they reach you. It is strongly advised
for any server that takes strangers' reports, lets its users take them, or is
open to people you don't know, so nobody can use the report form or an account
to put such a picture on your disk. A report that says a child is being abused
carries only where the post is, never the picture.

### Quarantine

If you find a picture on your server that no one should hold, quarantine it:
hrseSettings, _server settings_, _Moderation_, the _quarantine_ tab, with the
picture's address (or a file's hash). The server stops serving it at once - on
the web, in the app and to other servers - and keeps the file, sealed, because
preserving it may be your legal duty. The page says what to do next: don't look
at it again or copy it, report it (in Canada, Cybertip.ca; in the US, NCMEC's
CyberTipline), keep it sealed until the authorities say otherwise, and purge its
address from your CDN's cache. Quarantining also puts the picture's fingerprint
(PDQ) on your server's private refusal list: the same picture uploaded again,
resized or re-encoded and by anyone, is refused, and a copy arriving from
another server is sealed as it lands. The list is never published. **Release**
unseals a file; the record of what was held, when and by whom stays.

For a picture that is merely unwelcome, block it instead: Content control, _Your
public list_, with the picture's address. Blocking is public, like every entry
on your list. Everyone who trusts you to moderate gets the picture covered
wherever it's posted. As an administrator, your server also stops serving it and
lets it go, rather than keeping it as a quarantine does. A different file that
only looks like it, by its fingerprint, gets a warning, never a block: a
fingerprint can be faked on purpose, to get an innocent picture blocked.

## Backups

The node backs itself up without stopping. Ask it from the server settings, from
the machine itself, or as a node administrator:

```sh
curl -X POST http://127.0.0.1:5281/api/admin/backup           # -> 202 {"id": "20260925T183012Z", ...}
curl http://127.0.0.1:5281/api/admin/backup/20260925T183012Z  # 202 + the log while it runs; 200 when done
```

The result is `backup_<UTC time>.tar.gz` in `RINGTOME_BACKUP_DIRECTORY`. Each
database is copied under its own lock (a brief pause for that one database,
never the node), the journals after them, the blob store's metadata behind a
moment's write pause, and the archive is renamed into place only once it is
whole. **It contains the keys** - `envelope.key` and the key files - so it
restores on its own, and anyone holding it holds the node. To restore: stop the
node, unpack the archive into an empty data directory, start the node. The one
exception is an envelope key kept in `RINGTOME_ENVELOPE_KEY` rather than in
`envelope.key`: the archive cannot hold it (the backup's log says so), so keep
it somewhere the backups are not, and set it again before starting a restored
node.

A request that arrived through a proxy (an `X-Forwarded-For` header) is refused
unless it carries a node administrator's session. A proxy on the same machine
that adds no such header would look like the machine itself - but the endpoint
only ever writes the archive to disk and reports its path, so the most such a
request can do is start a backup, never read one. Reading one back - the list,
and the download in the server settings (`GET /api/admin/backups`,
`GET /api/admin/backups/<name>`) - takes a node administrator's session, never
the machine alone.

## Upgrading

Under the supervisor, upgrading is automatic (above). Otherwise, an upgrade is a
restart onto a newer binary or image: the node brings its databases forward
(migrations run on start), and that is the whole procedure. **There is no going
back** - a node refuses to open databases a newer version has already upgraded,
since nothing migrates down. So take a backup before each upgrade; it is your
rollback.

## How much computer

One CPU runs a small group that posts words and pictures. Encoding is the heavy
work: every upload is re-encoded on the server, and a video takes every thread
it is given for as long as it takes. So the node gives encoding one thread fewer
than the machine has, and encodes one upload at a time; on two or more CPUs that
leaves a CPU free for everything else, and people can keep using the site while
somebody's video encodes. On one CPU there is nothing spare: the site slows
while a video encodes. If people will upload video, use two CPUs or more.
`RINGTOME_MEDIA_THREADS` changes how many threads encode.

Memory: the node keeps what it reads often in RAM - each persona's notebook
index, public pages and pictures - within a budget it sizes to the machine. On a
server that is a quarter of the memory, leaving at least a gigabyte for
everything else (the databases' own caches, encoding, the operating system's
file cache); inside a container or a systemd unit with `MemoryMax=`, that limit
counts as the machine. The node says its budget once at start
(`cache budget 4.0 GB (server, 16.0 GB memory)`), and drops its caches when the
machine runs short (under a tenth of memory free). `RINGTOME_CACHE_MEMORY`
changes it.

## Settings

Everything is an environment variable. The ones an operator is likely to want:

| variable                        | default                                    | meaning                                                                                                                                                                                                                                                                  |
| ------------------------------- | ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `RINGTOME_BIND_ADDRESS`         | `127.0.0.1` (image: `0.0.0.0`)             | the address HTTP listens on                                                                                                                                                                                                                                              |
| `RINGTOME_PORT`                 | `5281`                                     | the HTTP port                                                                                                                                                                                                                                                            |
| `RINGTOME_P2P_PORT`             | chosen by the OS (image: `5282`)           | the UDP port for peer-to-peer (QUIC)                                                                                                                                                                                                                                     |
| `RINGTOME_DATA_DIRECTORY`       | `./data` (image: `/data`)                  | databases and keys - see above                                                                                                                                                                                                                                           |
| `RINGTOME_ENVELOPE_KEY`         | made on first boot, kept in `envelope.key` | the key that encrypts every private key at rest, 64 hex characters. Set, the node uses it and writes no `envelope.key` - and a backup does not hold it (see _Backups_)                                                                                                   |
| `RINGTOME_BACKUP_DIRECTORY`     | `<data directory>/backups`                 | where backups are written (left out of the backups themselves) - ideally another disk                                                                                                                                                                                    |
| `RINGTOME_PUBLIC_URL`           | unset                                      | the HTTPS address people reach this node at                                                                                                                                                                                                                              |
| `RINGTOME_PROXY_HOPS`           | `1`                                        | how many proxies stand in front of the node, each adding to `X-Forwarded-For` (a CDN in front of your nginx is 2); `0` for none. The visitor's address, for rate limits, is that many in from the right                                                                  |
| `RINGTOME_DISCOVERY`            | `mainline`                                 | `mainline` (the public DHT and relays), `off` (no discovery), or `local:<path>` (a private test network sharing a folder)                                                                                                                                                |
| `RINGTOME_ENVIRONMENT`          | `prod`                                     | `prod`, or `dev` (serves the UI from the source tree - development only)                                                                                                                                                                                                 |
| `RINGTOME_TENANCY`              | `multi`                                    | `multi` for a node that hosts other people; `single` for one person's own                                                                                                                                                                                                |
| `RINGTOME_NODE_NAME`            | the hostname                               | what this node is called on your devices list                                                                                                                                                                                                                            |
| `RINGTOME_ADMIN_PERSONA_ID`     | unset                                      | the address of the persona that administers the node (the first account otherwise)                                                                                                                                                                                       |
| `RINGTOME_STARTER_CONTACTS`     | the three built in                         | the people every persona made here begins knowing: `root:via[,via]:trust:interest:rebroadcasts[:moderates]`, `;` between them, or `none` for nobody. A list that will not parse refuses to boot                                                                          |
| `RINGTOME_MAX_UPLOAD_BYTES`     | 128 MiB (multi) / 1 GiB (single)           | the largest raw upload the node will accept                                                                                                                                                                                                                              |
| `RINGTOME_QUARANTINE_DIRECTORY` | the system temp dir                        | where uploads wait for processing; disposable                                                                                                                                                                                                                            |
| `RINGTOME_MEDIA_THREADS`        | the CPUs, less one (at least 1)            | how many threads encode pictures, sound and video - see _How much computer_                                                                                                                                                                                              |
| `RINGTOME_CACHE_MEMORY`         | a quarter of memory                        | how much the node's caches may hold: a size (`2GB`, `512MB`), a share (`40%`), or `0` for none - see _How much computer_                                                                                                                                                 |
| `RINGTOME_SERVE_CROWD`          | `true`                                     | `false` stops this node answering other nodes about the personas its people follow (its own devices and those personas' own nodes aside), offering itself as a place to fetch them, and naming those places when it turns a connection away as busy - for a metered link |
| `RINGTOME_CUSTOM_DOMAINS`       | `on`                                       | `off` stops this node serving the domains its personas claim - see _People's own domains_                                                                                                                                                                                |
| `RINGTOME_DOMAINS_TARGET`       | the public URL's host                      | the hostname people point their own domain at (a CDN pull zone's name), shown to them as a CNAME record                                                                                                                                                                  |
| `RUST_LOG`                      | node and requests at `debug`               | log filter, `tracing` syntax; `ringtome_node=info` is quieter                                                                                                                                                                                                            |

The rest (sync and admission budgets, proof-of-work prices) have defaults sized
for a small hosted node and are documented where they are read, in
`node/src/config.rs`.

The supervisor reads these as well (and `RINGTOME_DATA_DIRECTORY`,
`RINGTOME_BIND_ADDRESS` and `RINGTOME_PORT` above, to find the node):

| variable                                 | default                                | meaning                                                                                                                                                                                                                                                                             |
| ---------------------------------------- | -------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `RINGTOME_SUPERVISOR_DIRECTORY`          | `./ringtome-supervisor`                | installed node versions, `state.json`, `node.pid`                                                                                                                                                                                                                                   |
| `RINGTOME_BACKUP_DIRECTORY`              | `<supervisor directory>/backups`       | as above; under the supervisor it must be **outside** the data directory, since a restore replaces the data directory's contents                                                                                                                                                    |
| `RINGTOME_BACKUP_STRATEGY`               | `on-update`                            | `on-update` (before each update), `hourly`, `nightly` (04:00 UTC) - the last two also back up before updates - or `none`, which updates without a backup: a failed update then rolls back the binary but not the data, and the older binary will refuse data the newer one migrated |
| `RINGTOME_BACKUP_RETENTION`              | `7`                                    | how many `backup_*.tar.gz` to keep, newest first - including ones you made by hand                                                                                                                                                                                                  |
| `RINGTOME_AUTO_UPDATE`                   | `true`                                 | `false` runs the installed node and never looks for another                                                                                                                                                                                                                         |
| `RINGTOME_UPDATE_CHECK_SECONDS`          | `3600`                                 | how often to look for a release                                                                                                                                                                                                                                                     |
| `RINGTOME_UPDATE_HEALTH_TIMEOUT_SECONDS` | `600`                                  | how long a new version has to answer `/health` (migrations run first)                                                                                                                                                                                                               |
| `RINGTOME_UPDATE_PROBATION_SECONDS`      | `60`                                   | how long it must then stay up and healthy                                                                                                                                                                                                                                           |
| `RINGTOME_STOP_GRACE_SECONDS`            | `30`                                   | how long the node gets to exit after SIGTERM                                                                                                                                                                                                                                        |
| `RINGTOME_UPDATE_MANIFEST_URL`           | this repository's `server-latest.json` | where releases are described - for a fork's own releases                                                                                                                                                                                                                            |
| `RINGTOME_UPDATE_PUBLIC_KEY`             | this repository's release key          | the minisign public key releases must be signed with - for a fork's own releases                                                                                                                                                                                                    |
| `RINGTOME_SUPERVISOR_LOG`                | `info`                                 | the supervisor's own log filter                                                                                                                                                                                                                                                     |
