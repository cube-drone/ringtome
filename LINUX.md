# Horse Drawing Tycoon 2 on Linux

**The short version:** on Linux, run Horse Drawing Tycoon 2 as a small service
on your own computer, and use it from Chrome (or Firefox) at
`http://localhost:5281`. It starts when you log in, keeps itself up to date and
backs itself up, and it is much faster than the desktop app.

## Why not the desktop app?

Every release still ships the Linux desktop app (`.AppImage`, `.deb`, `.rpm`),
and it works. But it draws its window with WebKitGTK, the web engine Linux
desktops lend to apps, and that engine is slow: scrolling, drawing and the
screen effects all crawl compared to the same app in a real browser. The app
already admits it on its sign-in page ("works best from Chrome or Firefox").

Underneath, the desktop app is two things: a **Ringtome node** (the part that
keeps your posts, notes and keys, and talks to other people's nodes) and a
window to look at it through. On Linux it works better to keep the node and
replace the window with your browser. Every release ships the node on its own,
for servers, with a **supervisor** that keeps it running, updates it and backs
it up. Written for servers, it does exactly the same job on a laptop. This page
sets that up for one person on their own computer, with no root and nothing
listening beyond your own machine.

For running a node that _other_ people use, over the internet with HTTPS, see
[SERVER.md](SERVER.md) instead.

## What you need

- Linux on **x86_64** or **aarch64**, with glibc 2.28 or newer: anything from
  Debian 10, Ubuntu 20.04, Fedora 29 or RHEL 8 on.
- **systemd**, which almost every desktop distribution uses, to start the node
  when you log in.
- **Chrome** or **Chromium** (recommended), or **Firefox**. In Firefox on Linux
  the app switches off its CRT and snow effects, which that browser can't draw
  quickly.
- `curl`, `python3` and `tar`, to fetch the release (or download it by hand from
  the [releases page](https://github.com/cube-drone/ringtome/releases)).

## 1. Download the node

Everything goes in your home directory: the programs in `~/.local/opt/ringtome`,
your data in `~/.local/share/ringtome`.

```sh
mkdir -p ~/.local/opt/ringtome ~/.local/share/ringtome
cd ~/.local/opt/ringtome

# The newest release, described at one fixed address.
manifest=https://github.com/cube-drone/ringtome/releases/latest/download/server-latest.json
arch=$(uname -m)    # x86_64 or aarch64
read -r url sha < <(curl -fsSL "$manifest" | python3 -c '
import json, sys
p = json.load(sys.stdin)["platforms"]["linux-" + sys.argv[1]]
print(p["url"], p["sha256"])' "$arch")

curl -fLO "$url"
echo "$sha  $(basename "$url")" | sha256sum -c -
```

`sha256sum` should say `OK`. (Every tarball is also signed; to check the
signature by hand with minisign, see SERVER.md's _Checking what you downloaded_.
The supervisor checks both, sha256 and signature, on every update it installs.)

Unpack it, and keep the two programs:

```sh
tar xzf ringtome-server-*-linux-"$arch".tar.gz
mv ringtome-server-*-linux-"$arch"/ringtome ringtome-server-*-linux-"$arch"/ringtome-supervisor .
rm -r ringtome-server-*-linux-"$arch" ringtome-server-*-linux-"$arch".tar.gz
```

You now have `~/.local/opt/ringtome/ringtome` (the node) and
`~/.local/opt/ringtome/ringtome-supervisor` (which runs it).

## 2. Start it when you log in

A systemd **user** service: yours, started when you log in, no `sudo` anywhere.
Save this as `~/.config/systemd/user/ringtome.service`:

```ini
[Unit]
Description=Horse Drawing Tycoon 2 (a Ringtome node, for me)

[Service]
WorkingDirectory=%h/.local/share/ringtome
ExecStart=%h/.local/opt/ringtome/ringtome-supervisor
# One person's own node, sized like the desktop app's: a light memory budget,
# room for your own big uploads.
Environment=RINGTOME_TENANCY=single
Environment=RINGTOME_DEVICE=computer
Restart=always
# Long enough for the node's own grace period.
TimeoutStopSec=45

[Install]
WantedBy=default.target
```

(`mkdir -p ~/.config/systemd/user` first, if it isn't there.) Then:

```sh
systemctl --user daemon-reload
systemctl --user enable --now ringtome
systemctl --user status ringtome
```

`status` should say `active (running)`. To watch what it's doing:

```sh
journalctl --user -u ringtome -f
```

The node listens on `127.0.0.1:5281`, your own machine only. Nothing on your
network can reach that port.

**Keep it running while you're logged out** (optional): a user service stops
when you log out. Your node is how the people who follow you get your new posts
when your other devices are off, so if this computer stays on, let it keep
going:

```sh
loginctl enable-linger "$USER"
```

## 3. Open it

Go to **<http://localhost:5281>** in Chrome or Firefox and make your account.
The first account made on a node runs it, and that's you. Bookmark the page.
Chrome can also give it a window and a launcher icon of its own: ⋮ → _Cast, save
and share_ → _Install page as app_.

Already have a persona in the desktop app, or on another computer? Don't make a
new one: bring that one here (_your settings_ → _your computers_), and both
computers keep it in sync.

## Updates

The supervisor checks for a new release every hour. When it finds one, it checks
the download's sha256 and its signature against the release key built into the
supervisor, backs the node up, and starts the new version. If the new version
doesn't come up healthy and stay healthy for a minute, it puts the old version
and the backup back, and never tries that release again.

There's nothing to do but reload the page now and then. The supervisor doesn't
update itself; it changes rarely, and a release will say when it's worth
replacing (repeat step 1, then `systemctl --user restart ringtome`).

## Where everything is

| what                                     | where                                                  |
| ---------------------------------------- | ------------------------------------------------------ |
| the programs you installed               | `~/.local/opt/ringtome/`                               |
| your data: databases **and your keys**   | `~/.local/share/ringtome/data/`                        |
| the versions it has installed, its state | `~/.local/share/ringtome/ringtome-supervisor/`         |
| backups (the newest 7)                   | `~/.local/share/ringtome/ringtome-supervisor/backups/` |
| the service                              | `~/.config/systemd/user/ringtome.service`              |
| its log                                  | `journalctl --user -u ringtome`                        |

**The data directory is you.** It holds the keys that identify your personas and
decrypt your private notes. Lose it, along with every other computer your
persona is on, and that persona is gone; copy it, and you've copied it. The
backups hold the keys too, so keep them as private as the data.

By default a backup is taken only before each update. For a daily one as well
(at 04:00 UTC), add to the `[Service]` section:

```ini
Environment=RINGTOME_BACKUP_STRATEGY=nightly
```

Copying `backups/` to another disk now and then is a good habit. To restore one:
stop the service, empty `data/`, unpack the backup into it, and start the
service again.

## Changing things

Everything is an environment variable, set with another `Environment=` line in
the service, then `systemctl --user daemon-reload` and
`systemctl --user restart ringtome`. The ones you might want here:

| variable                    | default                             | meaning                                                                                                                                                                             |
| --------------------------- | ----------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `RINGTOME_PORT`             | `5281`                              | the port to open in your browser, if something else already uses 5281                                                                                                               |
| `RINGTOME_P2P_PORT`         | chosen by the system                | the UDP port for talking to other nodes. Fix it (say `5282`) and allow it in your firewall for faster, direct connections; without it, connections go through relays and still work |
| `RINGTOME_NODE_NAME`        | your computer's name                | what this node is called in _your computers_                                                                                                                                        |
| `RINGTOME_BACKUP_STRATEGY`  | `on-update`                         | `on-update`, `hourly`, `nightly`, or `none`                                                                                                                                         |
| `RINGTOME_BACKUP_RETENTION` | `7`                                 | how many backups to keep                                                                                                                                                            |
| `RINGTOME_AUTO_UPDATE`      | `true`                              | `false` to keep the installed version and never look for another                                                                                                                    |
| `RINGTOME_CACHE_MEMORY`     | a twentieth of memory, at most 1 GB | how much the node keeps in memory: `512MB`, `10%`, or `0`                                                                                                                           |

SERVER.md's _Settings_ lists the rest. Leave `RINGTOME_BIND_ADDRESS` alone: its
default keeps the node to your own machine.

## Removing it

```sh
systemctl --user disable --now ringtome
rm ~/.config/systemd/user/ringtome.service
rm -r ~/.local/opt/ringtome
```

That leaves your data in `~/.local/share/ringtome`. Delete that too only if
you're sure: unless your persona is on another computer, it's the only copy.
