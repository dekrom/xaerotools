<div align="center">

# XaeroTools

[![CI](https://github.com/dekrom/xaerotools/actions/workflows/ci.yml/badge.svg)](https://github.com/dekrom/xaerotools/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/dekrom/xaerotools)](https://github.com/dekrom/xaerotools/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**Browse, back up and share your Xaero's World Map — outside the game.**

**[Download for Windows / macOS / Linux](https://github.com/dekrom/xaerotools/releases/latest)** — unzip, double-click, done.

[Setup guide](#get-started) · [Share a map with your friends](#playing-together) · [Something didn't work?](#faq--something-didnt-work)

</div>

One small program on your PC. It reads the map folders your game already
writes and gives you:

- 🗺️ **A map viewer in your browser** — pan and zoom your whole archive like
  Google Maps, from block level out to the world border.
- 🔒 **Waypoint backup** — a waypoint deleted in game is never gone.
- 🧩 **Safe merging** — combine map folders and XaeroPlus databases without
  losing a tile or touching your originals.
- 📡 **A live shared map** — see your friends move and map in real time, on
  one map built from everyone's exploring. Terrain paints in as they travel,
  seconds before the game has saved it.

No accounts, no telemetry, nothing leaves your machine. The only online
feature (the 2b2t Atlas overlay) is off until you turn it on.

## Get started

Three steps, no installer, no account, nothing to configure.

### 1. Download

Pick the one file for your system from the
**[latest release](https://github.com/dekrom/xaerotools/releases/latest)**:

| Your system | File to download |
|---|---|
| **Windows** (any modern PC) | `xaerotools-windows-x86_64.zip` |
| **macOS** — Apple Silicon (M1–M4) | `xaerotools-macos-arm64.zip` |
| **macOS** — Intel | `xaerotools-macos-x86_64.zip` |
| **Linux** | `xaerotools-linux-x86_64.zip` |

Not sure which Mac you have? **Apple menu → About This Mac**. A chip that starts
with "Apple M" means Apple Silicon; anything saying Intel means Intel.

### 2. Unzip it

Right-click the downloaded `.zip` → **Extract All** (Windows) or double-click
it (macOS/Linux). You get a folder with three files: `xaerotools` (the
program), `START-HERE.txt` and `LICENSE`.

Unzip it somewhere you can find again — your Desktop is fine. **Do not run it
from inside the zip**; Windows will appear to work and then fail to save
anything.

### 3. Run it

Double-click **`xaerotools`**. A black console window opens — **that window is
the app**. Keep it open; closing it stops the map. Your browser then opens by
itself at `http://127.0.0.1:45746` with your map already loaded.

The first run on Windows and macOS needs one extra click, because the download
is not code-signed (a certificate costs hundreds per year). Every file is
built in public by GitHub Actions straight from this source, and
`SHA256SUMS.txt` on the release page lets you verify what you downloaded.

<details>
<summary><b>Windows — "Windows protected your PC"</b></summary>

A blue box appears. Click **More info**, then the **Run anyway** button that
appears underneath. Once, ever.

If SmartScreen is set to block instead of warn, or your antivirus quarantines
the file: right-click the `.zip` before extracting → **Properties** → tick
**Unblock** → **OK**, then extract again.

</details>

<details>
<summary><b>macOS — "Apple could not verify this app"</b></summary>

Easiest way: **System Settings → Privacy & Security**, scroll down — right
after you try to open it there is a line about `xaerotools` being blocked,
with an **Open Anyway** button. Click it, then confirm.

Or from Terminal (Cmd+Space, type `Terminal`, Enter). Type this, **with a
space at the end**:

```
xattr -d com.apple.quarantine 
```

then drag the unzipped `xaerotools` file into the Terminal window (it pastes
the path for you) and press Enter. Now double-click it.

</details>

<details>
<summary><b>Linux — it will not start</b></summary>

Mark it executable, then run it:

```
chmod +x xaerotools
./xaerotools
```

</details>

### What you should see

The console window prints the address it is serving on and how many maps it
found, then your browser opens. XaeroTools looks for map folders on its own —
the vanilla launcher plus CurseForge, Modrinth App, Prism Launcher, MultiMC,
ATLauncher and GDLauncher instances.

**Found nothing?** The page that opens has a folder picker — click **Browse**,
point it at your map folder, done. No terminal needed. You are looking for a
folder called `xaero` (or `XaeroWorldMap` inside it). Common locations:

| Launcher | Where the map folder lives |
|---|---|
| Vanilla launcher (Windows) | `%APPDATA%\.minecraft\xaero` |
| Vanilla launcher (macOS) | `~/Library/Application Support/minecraft/xaero` |
| Vanilla launcher (Linux) | `~/.minecraft/xaero` |
| CurseForge | `C:\Users\YOU\curseforge\minecraft\Instances\PACK\xaero` |
| Modrinth App | `%APPDATA%\ModrinthApp\profiles\PROFILE\xaero` |
| Prism / MultiMC | `…\instances\INSTANCE\.minecraft\xaero` |

You can add as many folders as you like — old backups, a friend's copy, an
external drive. They all show up in the same viewer, and XaeroTools only ever
*reads* them.

<details>
<summary><b>Starting it from a terminal instead (optional)</b></summary>

```
.\xaerotools serve --root "D:\backups\xaero" --root "C:\Users\you\.minecraft" --open
```

To open a terminal in the unzipped folder on Windows, type `cmd` into the
Explorer address bar and press Enter; `.\xaerotools` works there and in
PowerShell. On macOS and Linux the program is `./xaerotools` — see
[Step 1 of Playing together](#step-1--the-host-starts-the-server) for opening
a terminal there.

</details>

## The map viewer

Your whole archive, rendered in the browser — including the old-format
regions from the 1.12 era that make up most of a long-lived 2b2t map.

- **Coverage view**: instantly see everything you have ever explored.
- **Instant deep zoom**: a persistent render pyramid means even a 100+ GB
  archive opens zoomed-out in seconds — every region is decoded at most once
  per version of it on disk, across restarts.
- **XaeroPlus overlays**: NewChunks, OldChunks, Portals and friends drawn on
  the map, toggleable per database — each with its own colour swatch and an
  opacity slider, plus one button to put the whole panel back to defaults.
  Your colours travel in the permalink; opacity stays on the screen you set
  it on.
- **Waypoints**: searchable (emoji included), with copyable teleport commands.
- **Nether ⇄ Overworld**: see your nether highways under the overworld at 1:8
  scale, with coordinate conversion.
- **2b2t Atlas** (optional): overlay 1200+ community-documented locations
  from [2b2tatlas.com](https://2b2tatlas.com), filter by tag, jump to wiki
  and video links. From a source checkout you can also mirror the Atlas map
  imagery once with `scripts/atlas-mirror.py` (needs Python 3) and see it
  under the parts you haven't explored, served entirely from your own disk.
- Region grid, world border and highway guides, a measure tool, permalinks.

## Never lose a waypoint again

Every time XaeroTools starts, it backs up all waypoints from every account
and instance into its own vault. The same waypoint seen from three accounts
becomes one entry. If a waypoint disappears from the game — deleted, corrupted,
wrong file overwritten — it stays in the vault, marked *archived*, and can be
exported straight back into game-ready files:

```
xaerotools waypoints sync                                    # back up right now
xaerotools waypoints list --world Multiplayer_2b2t
xaerotools waypoints export --world Multiplayer_2b2t -o restore/ --include-archived
```

Copy the exported files into any account's `.minecraft/xaero/minimap/` (game
closed) and the waypoints are back in game.

## Merging map folders

Combine an old backup with your current map, or your map with a friend's —
in the viewer's **Tools** tab, or from a terminal. Every merge is a **dry run
first** — it prints exactly what it would do and changes nothing until you
add `--apply` (**Apply** in the Tools tab):

```
.\xaerotools merge "D:\old-backup" "C:\...\xaero" -o "D:\merged"          # preview
.\xaerotools merge "D:\old-backup" "C:\...\xaero" -o "D:\merged" --apply  # do it
```

- Where both sides mapped the same region, it merges **tile by tile** —
  newest wins, nothing is clobbered.
- `Multiplayer_2b2t` vs `Multiplayer_2b2t.org` style splits are detected and
  paired up for you.
- XaeroPlus databases merge too, keeping your oldest "first seen" history.
- Your source folders are **never modified**, and the output must be an
  empty folder.
- If a merge is interrupted, `--resume` continues it into the same output
  instead of starting over: finished regions are left alone, and a file the
  interruption truncated is written again rather than kept.
- Minecraft 26.3 saves its maps in a format older versions cannot read. If
  the result is for an older game, add `--compat`: those regions are
  rewritten in the previous format (7.8), which older versions read and 26.3
  still does.
- After `--apply` it prints how to put the result into the game: close the
  game, then swap in the merged world folders, keeping the old ones as a
  backup.

`.\xaerotools db-merge A.db B.db -o Merged.db --apply` merges databases on
their own.

## Filling the gaps from a world download

Public 2b2t world downloads cover ground you never walked. `import-zvcr`
converts one into ordinary Xaero map data, which you then merge underneath your
own — your map wins wherever you actually went, the download fills the rest.

```
.\xaerotools import-zvcr --src "D:\wdl\nether" -o "D:\from-download"
.\xaerotools merge "D:\from-download" "C:\...\xaero" -o "D:\merged" --apply
```

It reads the [zvcr3d](https://github.com/2b2tplace/zvcr) format the 1M release
ships in, and reproduces the game's own column algorithm rather than inventing
a look of its own — including XaeroPlus's Nether roof removal, so a converted
Nether looks like the one you fly over, not a sheet of bedrock. On a region
that both sources cover, the converted pixels match what the game itself wrote
for 100% of block choices and 99.99% of heights; what differs is what actually
changed on the server between the two captures.

Each converted region is stamped with the date the download actually observed
it, not with today, so the merge's usual "newest wins" weighs the two sources
honestly — your captures win where they are more recent, the download wins
where it is. If you would rather your own map win everywhere it has data,
pass `--prefer b` (with your archive as the second path).

The download ships as SquashFS ring images; `scripts/import-1m-wdl.sh` walks
them one at a time so you never need to extract all of it at once, and can be
rerun to pick up where it stopped.

## Playing together

The map is live on its own: while the game runs, new exploring appears in the
browser without reloading anything.

To build **one shared map from everyone's exploring**, one person runs
XaeroTools and everyone installs the
**[Companion addon](https://github.com/dekrom/xaerotools-companion)**. You get
live player markers, a terrain preview seconds ahead of the saved data, and
every player's freshly-mapped regions merged into a single map — plus a
private per-player backup on the host.

### Who needs what

| | Needs |
|---|---|
| **The host** — one person, the "server" | XaeroTools running on their PC, left open. A decent upload and a machine that stays on. |
| **Each player** — including the host | Fabric + Fabric API + Meteor Client + Xaero's World Map + the Companion addon |
| **Watching only** | Nothing. Just the map's address in a browser. |

The host does **not** need a dedicated server, a VPS or a domain. A normal PC
is fine. Any Companion release works with any XaeroTools release 0.2 or newer.

### Step 1 — the host starts the server

Pick the situation that matches your group.

Sharing with friends (B, C and D) is started from a terminal opened in the
unzipped folder:

| | How to open a terminal there | How to run the program |
|---|---|---|
| Windows | click the folder's address bar in Explorer, type `cmd`, press Enter | `.\xaerotools` |
| macOS | open Terminal (Cmd+Space, `Terminal`), type `cd ` with a space, drag the folder into the window, press Enter | `./xaerotools` |
| Linux | right-click inside the folder → **Open in Terminal** | `./xaerotools` |

Every command below is shown both ways. Close the double-clicked window
first, if it is still open: only one XaeroTools can use the port.

<details open>
<summary><b>A. Just testing on your own PC</b></summary>

Run XaeroTools normally (double-click it). The address is
`http://127.0.0.1:45746` and the addon's defaults already point there. **No
token needed** — the addon and the server are on the same machine, and the
server was started without a password.

That shortcut ends as soon as you start it for friends (B, C or D): from then
on the addon on your own PC needs a token too, like everyone else's
([Step 2](#step-2--the-host-makes-one-token-per-player)).

Skip straight to [Step 3](#step-3--each-player-installs-the-mods).

</details>

<details>
<summary><b>B. Friends in the same house (same Wi-Fi/router)</b></summary>

A password is mandatory — without it everyone on the network could read your
map. Put it in a text file instead of typing it on the command line, where
your shell history and every other program on the PC can read it:

1. Make a file called `password.txt` in the unzipped folder, holding just the
   password on its first line — Notepad on Windows, TextEdit on macOS
   (**Format → Make Plain Text** first), any text editor on Linux. At least 4
   characters; spaces at the end of the line are ignored.
2. Start the server in LAN mode:

   **Windows:**

   ```
   .\xaerotools serve --lan --password-file password.txt
   ```

   **macOS / Linux:**

   ```
   ./xaerotools serve --lan --password-file password.txt
   ```

Windows will pop up a firewall prompt the first time. **Tick "Private
networks" and allow it** — if you miss this, nobody can connect.

The window then prints the address friends use, on the line after
`XaeroTools listening on …`:

```
on your network (Wi-Fi/LAN): http://192.168.1.42:45746 — over Tailscale, use the address `tailscale ip -4` prints instead
```

If it says it could not find this machine's network address, look it up:

| | Command | Look for |
|---|---|---|
| Windows | `ipconfig` | `IPv4 Address` — e.g. `192.168.1.42` |
| macOS / Linux | `ip addr` (or `ifconfig`) | the `192.168.x.x` / `10.x.x.x` address |

Your group's address is then `http://192.168.1.42:45746` — substitute your own
number. Give players that address and the password. Port 45746 taken, or you
want another one? Add `--port N`; `xaerotools help` lists every command and
flag.

Everyone with the password sees **everything this XaeroTools has loaded**,
not only the group's map — read
[What actually gets shared](#what-actually-gets-shared) before you hand it out.

</details>

<details>
<summary><b>C. Friends over the internet (recommended: Tailscale)</b></summary>

XaeroTools speaks plain HTTP on purpose, so do **not** port-forward it to the
open internet. Put everyone on the same private network instead —
[Tailscale](https://tailscale.com) is free for personal use and takes about
two minutes:

1. Everyone installs Tailscale and signs in with **their own** account. Never
   hand out your own login: it opens every device on your Tailscale network,
   not just this one.
2. The host shares just the PC that runs XaeroTools: in the Tailscale admin
   console, **Machines** → the **⋯** menu next to that PC → **Share** → copy an
   invite link, and send it to each friend. They accept it with their own
   account and see that one machine, nothing else.
3. On the host, get its Tailscale address: `tailscale ip -4` — it looks like
   `100.101.102.103`.
4. Make `password.txt` and start the server the same way as LAN mode (B):

   **Windows:**

   ```
   .\xaerotools serve --lan --password-file password.txt
   ```

   **macOS / Linux:**

   ```
   ./xaerotools serve --lan --password-file password.txt
   ```

5. Players use `http://100.101.102.103:45746` — the Tailscale address, not the
   Wi-Fi one the window prints.

This is encrypted end to end by Tailscale, works from anywhere, and needs no
router changes.

</details>

<details>
<summary><b>D. Behind a TLS reverse proxy you already run (advanced)</b></summary>

Make `password.txt` as in B, then start XaeroTools with it and **without**
`--lan`, so it only listens on `127.0.0.1`, where the proxy reaches it:

**Windows:**

```
.\xaerotools serve --password-file password.txt
```

**macOS / Linux:**

```
./xaerotools serve --password-file password.txt
```

**Never put a proxy in front of a server started without a password.** To the
server, every visitor the proxy forwards is then you, sitting at the PC: the
whole map, your waypoints, token minting, folder browsing and the merge
tools, with no login. A password makes every visitor log in, turns those
tools off and makes every addon use a token. (`--ingest-require-token` alone
is not enough; the server refuses it without a password.)

Point the proxy at `http://127.0.0.1:45746`. It must pass on the Host the
browser used, port included, and the WebSocket upgrade. nginx:

```nginx
location / {
    proxy_pass http://127.0.0.1:45746;
    proxy_set_header Host $http_host;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

Use `$http_host`, not `$host`: `$host` drops a non-standard port, and nginx's
default sends `127.0.0.1` instead. Either way the live map then stays on
`live: reconnecting…` (the server answers 403 `cross-origin websocket
rejected`), and the viewer's buttons that write get 403 too. Caddy needs
nothing extra: `reverse_proxy 127.0.0.1:45746`. `X-Forwarded-Proto` lets the
login cookie be marked secure on HTTPS (Caddy sends it by default).

Run the proxy on this machine if you can. Use `--lan` only when it runs on
another one — that also opens the plain-HTTP port on every network interface
of this one, and every viewer then reaches the server from the proxy's one
address, which may hold at most 64 open connections: a busy group gets some
tiles refused (the proxy shows 502) until the next redraw.

</details>

### Step 2 — the host makes one token per player

Each player gets their own token, tied to their account name. On the **host's**
machine, in a second terminal opened in the same folder (the server can keep
running — new tokens are picked up immediately, no restart), list every
player, **yourself included**:

**Windows:**

```
.\xaerotools tokens generate Notch Jeb YourOwnName
```

**macOS / Linux:**

```
./xaerotools tokens generate Notch Jeb YourOwnName
```

**Make one for yourself too.** Once the server runs with a password (B, C or
D), the addon on the host's own PC needs a token like everyone else's — the
no-token shortcut exists only for the plain double-click server (A). Without
one your marker and live preview never appear, and your map is never merged
into the group's.

It prints each token **once**. Send each player their own privately — a DM,
not a public channel. `tokens list` shows who has one; `tokens revoke <name>`
takes it back. If you started the server with `--config PATH`, add the same
`--config PATH` to every `tokens` command.

One message per friend has everything they need — fill in your address, the
password and their token:

```
Map:    http://192.168.1.42:45746   (password: ...)
Addon:  https://github.com/dekrom/xaerotools-companion/releases/latest
        (the one jar for your Minecraft version, next to Fabric API,
        Meteor Client and Xaero's World Map)
Meteor: XaeroTools tab → Connection → server-url http://192.168.1.42:45746,
        token ..., then turn on enabled
Then:   join the server, and type .xt sync once in chat
```

> **Note:** the map's **Share panel** can also mint tokens, but only when the
> server is running unprotected on your own machine. Starting it with a
> password deliberately disables token, merge and map-root management in the
> web UI — otherwise anyone with the password could mint credentials. **When
> you are sharing, use the command above.**

The name must match the Minecraft account that will use it. Players on the
same PC using several alts can put one `NAME=TOKEN` line per account into the
addon's `account-tokens` list.

### Step 3 — each player installs the mods

In order, all for the **same Minecraft version**:

1. **[Fabric Loader](https://fabricmc.net/use/installer/)** for your Minecraft
   version — run the installer, pick your version, install. It is not a jar
   for the `mods` folder; the installer does it.

The rest are jars, all in the same `mods` folder:

2. **[Fabric API](https://modrinth.com/mod/fabric-api)** — Xaero's World Map
   will not start without it.
3. **[Meteor Client](https://meteorclient.com/)** — download the jar for the
   same Minecraft version.
4. **[Xaero's World Map](https://modrinth.com/mod/xaeros-world-map)** — this is
   what actually draws the map the addon uploads.
   ([XaeroPlus](https://github.com/rfresh2/XaeroPlus) on top is optional and
   works great.)
5. **The Companion jar** — from the
   [latest Companion release](https://github.com/dekrom/xaerotools-companion/releases/latest),
   **exactly one**, matching your Minecraft version.

Where the `mods` folder is:

| Launcher | Path |
|---|---|
| Vanilla launcher (Windows) | `%APPDATA%\.minecraft\mods` |
| Vanilla launcher (macOS) | `~/Library/Application Support/minecraft/mods` |
| Vanilla launcher (Linux) | `~/.minecraft/mods` |
| CurseForge / Prism / MultiMC / Modrinth | that instance's own `mods` folder |

Paste the address into Windows Explorer or press Cmd+Shift+G in Finder. Start
the game once to confirm it loads; if Fabric reports a missing mod, it names
it.

### Step 4 — each player points the addon at the server

In game, open Meteor's GUI (**Right Shift** by default) and click the
**XaeroTools** tab in the top bar, next to Config. Under **Connection**:

| Setting | What to put |
|---|---|
| `server-url` | The host's address, written in full with `http://` and the port, e.g. `http://192.168.1.42:45746`. The host keeps the default `http://127.0.0.1:45746`. |
| `token` | The token the host sent you. Leave it empty only if the server is on *your* PC **and** was started without a password (option A). |
| `player-name` | Leave empty — it uses your account name. Only set it if your token was made for a different spelling. |
| `game-server` | Leave empty: the first multiplayer server you join is filled in, and from then on nothing is sent from any other server or from a singleplayer world. **Host:** your addon talks to `127.0.0.1`, which counts as your own archive, so it is not filled in for you and every world you play is shared — type the group's server here, as written in your server list (e.g. `connect.2b2t.org`). |

Then flip **enabled** on (or type `.xt on` in chat). Test the connection with
`.xt ping`: it sends one position and prints the server's answer —
`position accepted — the link works.` means you are in. `.xt status` shows the
link's state at any time (`connected`, `server unreachable`, `paused — not on
…`) and, on a second line, the last answer each channel got.

### Step 5 — the first upload

Each player joins the group's server and runs this once, in chat:

```
.xt sync
```

That uploads the map you already have of the world you are playing — the
initial backup. It can take a while on a big archive; `.xt status` shows the
queue draining, and `.xt sync cancel` stops it. Afterwards the watcher keeps
everything current by itself: explore, and regions upload seconds after the
game saves them. Old maps are safe to upload: every region carries the date
your game saved it, and where two players have the same spot, the newer
observation wins.

If part of your map of that server sits in another world folder (Xaero names
it after the address you joined with, so `Multiplayer_2b2t` and
`Multiplayer_2b2t.org` are two folders), `.xt sync <folder name>` uploads that
folder too, under its own name. The host can store such a name under the
group's with `--ingest-alias` (see
[If it is not working](#if-it-is-not-working)). `.xt sync all` uploads every
world on your PC, singleplayer and other servers included — not something to
run against a group's map.

### Watching the shared map

Anyone opens the host's address in a browser — `http://192.168.1.42:45746`,
or `127.0.0.1:45746` on the host itself. With a password you are asked for it
once. You will see live markers for everyone connected, a Players panel with
click-to-follow, and the merged map filling in as people explore — the world
marked **live uploads (merged)** in the **World** panel.

### Playing on the shared map in game

The group's map lives on the host, in the ingest folder's `merged`
subfolder: `%APPDATA%\xaerotools\ingest\merged` on Windows,
`~/.local/share/xaerotools/ingest/merged` on macOS and Linux (or the `ingest`
folder next to `--config PATH`, or `--ingest-dir PATH`, when the server was
started with one). The host merges it into their own game folder like any
other map, into a new folder (the server can keep running). Run the first
line, read what it would do, then the second:

**Windows:**

```
.\xaerotools merge "%APPDATA%\xaerotools\ingest\merged" "%APPDATA%\.minecraft" -o shared-map
.\xaerotools merge "%APPDATA%\xaerotools\ingest\merged" "%APPDATA%\.minecraft" -o shared-map --apply
```

**macOS / Linux:**

```
./xaerotools merge ~/.local/share/xaerotools/ingest/merged ~/.minecraft -o shared-map
./xaerotools merge ~/.local/share/xaerotools/ingest/merged ~/.minecraft -o shared-map --apply
```

(On macOS write the game folder as
`"$HOME/Library/Application Support/minecraft"`, quotes included; under
another launcher, use that instance's folder.) When it is done it says
what to do next: **close the game**, then replace each world folder in
`.minecraft/xaero/world-map/` and `.minecraft/xaero/minimap/` with its copy
from `shared-map`, keeping the old folders as a backup. If anyone in the group
plays Minecraft 26.3 and you play an older version, add `--compat` to both
lines, or your game cannot read the regions they uploaded.

To hand the map to a friend, zip only that world's folder from
`shared-map/world-map/` (the `minimap` folder holds your own waypoints) and
send it. They unzip it into a new folder `shared/world-map/` next to their
`xaerotools` and run the same two lines, with `shared` in place of the
ingest folder and their own game folder as the second path, then swap the
result in the same way.

### Chat commands

| Command | Does |
|---|---|
| `.xt on` / `.xt off` | Turn the live link on or off |
| `.xt status` | The link's state, queue length, what has been sent, and the last answer per channel |
| `.xt sync` | Upload your whole existing map of the world you are playing, once |
| `.xt sync <world>` | Same, for one world folder by name |
| `.xt sync all` | Every world folder on your PC — singleplayer and other servers too |
| `.xt sync cancel` | Stop a running sync |
| `.xt ping` | Send one position now and print the server's answer — tests the connection |

### What actually gets shared

**Players:** your position, a live preview of the terrain around you, and the
map regions your game saves — only while you are on the server in
`game-server` (Step 4). Singleplayer worlds and other servers are never sent,
except by an explicit `.xt sync all` or `.xt sync <world>`. **Cave layers stay
on your PC** unless you turn `upload-caves` on, and the host can refuse them
outright with `--ingest-no-caves`.

Xaero's World Map, in its default cave mode, saves the Nether — and anywhere
under a roof — as cave layers, so with `upload-caves` off that mapping is not
shared at all; the addon says so in chat after a few seconds of it. Turn
`upload-caves` on (under **Map Upload**) to share it; in the viewer it shows
up under **World → Layer**, not on the surface. Switching the World Map's cave
mode off instead maps the surface the group sees — but in the Nether only
with XaeroPlus's Nether Cave Fix on, or the surface you share is the bedrock
roof.

**Host:** everyone with the viewer password sees **everything this XaeroTools
has loaded**, not just the group's map: every world it found on your PC
(singleplayer and other servers included), your waypoints — archived ones too
— and your XaeroPlus overlays. To serve only what the group uploads, give the
shared server a folder of its own: an empty map root plus its own config
(tokens) and vault:

**Windows:**

```
.\xaerotools serve --lan --password-file password.txt --root share\empty --config share\config.json --vault share\vault.db
```

**macOS / Linux:**

```
./xaerotools serve --lan --password-file password.txt --root share/empty --config share/config.json --vault share/vault.db
```

and add `--config share\config.json` (`share/config.json`) to every `tokens`
command. The uploads then land in `share/ingest`. In that layout your own map
is not read from disk either: your addon uploads it with your token like
everyone else's. To share your XaeroPlus finds too, set your `server-url` to
the address your friends use rather than `127.0.0.1` — highlight sync skips a
server on this machine — and `game-server` then fills itself in like theirs.

If you run XaeroPlus, the chunks it finds are shared too — `highlight-sync` is
**on by default**. That is rows out of nine databases (new chunks by either
detection and their inverses, old/modern chunks, portals, old biomes and
breadcrumb trails), so the group map shows everyone's finds and not just your
own. Only modules you have enabled produce anything, the databases themselves
never leave your PC — only the rows — and none of it runs against a server on
your own machine, which reads those databases directly anyway. Turn it off in
the **XaeroTools** tab if you would rather keep your finds to yourself.

The addon only ever *reads* your Xaero folder — your own local map keeps
working exactly as before. Nothing is sent anywhere except the server address
you typed in.

### If it is not working

| Symptom | Fix |
|---|---|
| `.xt status` says `invalid server-url` | Write the address in full, with `http://` and the port, e.g. `http://192.168.1.42:45746`. |
| `server unreachable` / `.xt ping` gets no answer | The server is not running, was started without `--lan`, or the firewall blocked it. On Windows, allow `xaerotools` on **Private networks**. Uploads wait and resume by themselves once it answers. |
| `the server rejected the token (401)` | Wrong or revoked token, or no token at all. Host: `tokens list`, then re-issue. Uploads wait and resume as soon as the right token is pasted — no need to sync again. |
| `the server refused your position (403)` | The token was made for another name: `player-name` (or the NAME in `account-tokens`) has to be the account the token was generated for. |
| Friends show up, the host does not | Under a password the host's addon needs a token too: `tokens generate <your name>`, paste it, keep `server-url` at `http://127.0.0.1:45746`. |
| `paused — not on …` | You are on a different server than `game-server`. Another address for the same server (`2b2t.org` vs `connect.2b2t.org`) counts as different: fix it under **Connection**. |
| Works on the host, not for friends | The server was started without `--lan`. Plain `serve` listens on `127.0.0.1` only. |
| Nobody can reach it over the internet | Use Tailscale (option C). Do not port-forward plain HTTP. |
| Marker moves, but no terrain appears | Xaero's World Map is not installed, the game has not saved that area yet (run `.xt sync` once), or you are mapping a cave layer — see [What actually gets shared](#what-actually-gets-shared). |
| A friend's map shows up as a separate world | Their game names the world after the address they joined with (`Multiplayer_2b2t.org` vs `Multiplayer_2b2t`). Restart the server with `--ingest-alias "Multiplayer_2b2t.org=Multiplayer_2b2t"` (repeat it per name) and new uploads land in one map. What already arrived under the other name stays a separate world: the friend runs `.xt sync` once more to send it again under the shared name. |
| `port 45746 is already in use` | Another XaeroTools (the double-clicked one?) is running — close it, or pass `--port N`. |
| The map never goes live behind a proxy (`live: reconnecting…`) | The proxy does not pass the Host header or the WebSocket upgrade — see option D. |
| Browser asks for a password you did not set | That is the server's `--password-file`; ask the host for it. |
| Share panel says tools are disabled | Expected on a server with a password — use the `tokens` CLI on the host (Step 2). |

## Every map version since 1.12

A long-lived archive is not one format: on a real 2b2t archive measured here,
62% of the main overworld folder was still in the 1.12-era format, next to
current-version data in the same folder. XaeroTools reads **every save
version the game itself can read** and writes the current format, which loads
straight back into the game. Vanilla Xaero's and XaeroPlus maps both work,
including mixed archives.

## Why you can trust it

- Open source (MIT), small dependency tree, no telemetry.
- One portable binary — no installer, no services, nothing running in the
  background.
- Listens on `127.0.0.1` only, unless you explicitly share with
  `--lan --password-file`.
- Merges are dry-run by default, atomic, and self-checked — and tested
  against a 1,563-region corpus of real 2b2t data: re-encoding current-format
  regions is **bit-for-bit identical**.
- A broken region file never takes the viewer down — it leaves a hole in the
  map and gets listed in diagnostics.

<details>
<summary><b>Building from source</b></summary>

```
# Rust 1.85+ (Node 20+ only if you change the web UI)
cargo build --release
./target/release/xaerotools
```

Or use the one-shot scripts: `./setup.sh` (Linux/macOS) or
`powershell -ExecutionPolicy Bypass -File setup.ps1` (Windows) — they install
the Rust toolchain if missing and build everything. On Linux, `./install.sh`
puts `xaerotools` on your PATH with an app-menu launcher.

The block/biome color table (`assets/colortable.bin`) ships pre-generated.
Regenerate it from any official client jar with:

```
cargo run -p xaero-colorgen -- --mc-version 1.21.8 --out assets/colortable.bin
```

It contains only derived per-block average colors — no Mojang assets are
redistributed. The full format documentation lives in `docs/PLAN.md`, and the
live-share client contract in `docs/INGEST.md`.

</details>

## FAQ / something didn't work

- **Windows says it "protected your PC".** Normal for an unsigned app —
  click **More info**, then **Run anyway**. See [Get started](#get-started).
- **macOS says it can't verify the app.** A one-time unblock — see
  [Get started](#get-started).
- **My antivirus flags it.** A false positive that small unsigned programs
  get.
  Every download is built in public by GitHub Actions from this source, and
  `SHA256SUMS.txt` on the release page lets you verify your file.
- **It says "port 45746 is busy — using 45747 instead".** That's fine — use
  the address the window prints. Only the plain double-click start moves on
  like this; with `--lan` or `--port` a busy port stops it with an error
  instead, because friends already have the address.
- **No maps were found.** The page that opens lets you add your map folder
  right in the browser. Where to look: CurseForge keeps instances under
  `C:\Users\YOU\curseforge\minecraft\Instances\PACK\xaero`, the Modrinth App
  under `%APPDATA%\ModrinthApp\profiles\PROFILE\xaero`.
- **Where does XaeroTools keep its own data?** `%APPDATA%\xaerotools` on
  Windows, `~/.local/share/xaerotools` elsewhere. Your game folders are only
  ever read.
- **Does anything go online?** No — everything stays on your machine. The
  two opt-ins are the 2b2t Atlas overlay and `--lan` sharing.
- **I closed the black window and the map stopped.** By design — that window
  is the app. Double-click `xaerotools` to start it again.
- **Do I need to close Minecraft first?** No. Run both at once — that is the
  point. XaeroTools only reads the map files the game writes. The one
  exception is copying a merged map back into the game folder: do that with
  the game closed.
- **Will this change or break my in-game map?** No. Your game folders are
  opened read-only. Merges never touch the originals: they write a new folder
  and are a dry run until you add `--apply`.
- **How do I update to a new version?** Download the new zip and replace the
  old `xaerotools` file. Your settings, tokens and waypoint vault live
  elsewhere (`%APPDATA%\xaerotools` / `~/.local/share/xaerotools`) and are
  kept.
- **Can I run it on a home server / Raspberry Pi?** Yes — any always-on Linux
  box works, with `--lan --password-file /path/to/file` (first line = the
  password; a BOM and trailing spaces are ignored; `--password PW` also works,
  but every local user can read it in `ps`). It is a single binary with no services to install. The prebuilt Linux download is x86-64 only, so on an ARM board
  (a Pi included) build from source instead.
- **Is there more than this page covers?** `xaerotools help` lists every
  command and flag, including the read-only archive surveys `stats` and
  `doctor`, `render` (an area to one PNG) and `import-anvil` (a plain
  Minecraft world download to Xaero map data).

## Roadmap

- Zero-install browser version (WASM) — open your folder in a tab, run
  nothing.
- JourneyMap 1.12.2 archive import.

## Credits & prior art

- [Xaero96](https://chocolateminecraft.com/) — Xaero's World Map / Minimap.
- [rfresh2/XaeroPlus](https://github.com/rfresh2/XaeroPlus) — the databases
  this tool understands, and the best living reference of the save pipeline.
- [Gjum's xaero-format notes](https://github.com/Gjum/voxelmap-cache/blob/master/xaero-format.md)
  and [DanDucky/XaerosMapFormat](https://github.com/DanDucky/XaerosMapFormat) —
  community format documentation.
- [rebane2001's Coordman](https://github.com/rebane2001) — the 1.12.2-era
  JourneyMap browser viewer this project is a spiritual successor to.
- [2b2t Atlas](https://2b2tatlas.com) — the community location database.

## License

MIT.
