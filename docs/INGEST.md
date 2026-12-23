# Ingest — the live-mode client contract

How a client (a Meteor/Fabric addon, a script, anything that can POST)
feeds live player positions and freshly-mapped region data into a running
XaeroTools server. This is the live-share seam designed in
`adr/007-live-share-seam.md`, both halves implemented; everything below is
derived from the code and is the contract to build against.

## Overview

`xaerotools serve` is live mode — there is no extra flag. One binary, one port
(default `45746` on `127.0.0.1`; a plain start without `--port` or `--lan`
that finds it busy tries up to 19 more ports from the base and prints the one
it chose, while with `--port` or `--lan` a busy port is a startup error — so
make the base URL configurable). Clients
POST their position about once a second; the viewer shows a live marker per
player (with heading) and a Players panel, updating in place over the
`/ws/live` WebSocket. Positions live in memory only — nothing is persisted,
and a restart starts with an empty roster.

## Getting a token

**A client on the server's own machine needs no token** — while the server
itself listens on loopback and has no viewer password. Connections from
loopback (`127.0.0.1` / `::1`) may then omit the `Authorization` header
entirely and just declare their player name — positions already carry it in
the body, and the other routes send it in an `X-XT-Player` header. Tokens
gate *remote* connections; a local process could read the config file the
tokens live in anyway, so demanding one of it adds setup without adding
security. Three edges to know: a token that *is* presented is always
validated, even from loopback (a revoked or mistyped token fails 401 instead
of silently falling back); browser pages get no exemption (cross-origin
requests are rejected, and a tokenless request on any route must carry
`Content-Type: application/json` or `application/octet-stream`, types no
hostile page can send without a CORS preflight — anything else is 415
`tokenless ingest needs Content-Type application/json or
application/octet-stream`); and the exemption does not exist on a server
with a password (`--password-file` / `--password`, so never under `--lan`),
where the host's own client needs a token like everyone else's.

The peer address only means "this machine" when nothing sits in front of the
server: a reverse proxy on the same box makes *every* client a loopback peer,
and one that forwards `Host: 127.0.0.1` (nginx's default) also hands every
visitor the local-only tools. A proxied server must therefore run with a
viewer password — `xaerotools serve --password-file <path>`, without `--lan`,
so it keeps listening on `127.0.0.1` for the proxy. The password turns the
tokenless exemption and the local-only tools off together, and its local
clients then use tokens like everyone else. `--ingest-require-token` alone
would close only the ingest half, so the server refuses it without a
password (exit 2); with one it changes nothing. The proxy settings are under
[Security model](#security-model).

Remote clients authenticate with per-player bearer tokens, generated on the
server box:

```bash
xaerotools tokens generate Account1 Account2   # prints each token — shown once
xaerotools tokens list                         # player, first 8 chars, age
xaerotools tokens revoke Account1
```

The viewer's **Share** panel does the same in the browser (`/api/tokens`:
GET lists player/prefix/age, POST `{player}` returns the token once, DELETE
`{player}` revokes). Like the roots and merge tools it is local-only —
disabled (403) whenever the server has a password, so remote viewers can
never mint credentials.

- One token per player: `generate` for an existing player **replaces** the old
  token, which stops working immediately, and says so. `revoke` removes it.
- `generate` and `revoke` take several names at once. `generate` trims each
  name and checks every one against the rule region `world` uses (below)
  before it writes anything: one bad name exits 2 and mints nothing. `revoke`
  matches names exactly and exits 1 if any of them had no token, after
  revoking the ones it found.
- Tokens are 64 lowercase hex chars (32 OS-random bytes).
- They live in the server config file:
  `~/.local/share/xaerotools/config.json` (platform equivalent — the same
  directory as the default vault; `--config PATH` overrides it on both `serve`
  and `tokens`). The file is forced to mode `0600` on every save and load.
- A **running server picks up generate/revoke within ~1 s** (it re-stats the
  config on ingest attempts, throttled to once per second). No restart needed.

Store the token in the client's own config file, never in shell arguments.

## POST /ingest/v1/position

### Request

```
POST /ingest/v1/position
Authorization: Bearer <token>
Content-Type: application/json
```

The token goes **only** in the `Authorization` header — never in query
parameters, and the server never logs it. Loopback clients may drop the
header; the body's `player` then names them directly (same safe-character
rule as region `world`, else 400). Body:

```json
{"player": "Account1", "dim": "minecraft:overworld",
 "x": 123.5, "y": 64.0, "z": -420.5, "yaw": 180.0}
```

| field    | type   | meaning |
|----------|--------|---------|
| `player` | string | account name; must equal the player the token was generated for (ASCII case ignored — the marker carries the token's spelling), else 403 |
| `dim`    | string | dimension id — see below |
| `x` `y` `z` | number (f64) | player position in **block coordinates**, as doubles |
| `yaw`    | number (f32) | facing in **degrees, Minecraft convention**: 0 = south (+Z), 90 = west (−X); any finite value is accepted (no 0–360 wrapping required) |

All six fields are required; unknown extra fields are ignored. There is no
client timestamp — the server stamps arrival time.

Working example:

```bash
TOKEN=$(cat token.txt)   # keep tokens in a 0600 file, not in the command line
curl -sS -o /dev/null -w '%{http_code}\n' \
  -X POST http://127.0.0.1:45746/ingest/v1/position \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"player":"Account1","dim":"overworld","x":123.5,"y":64.0,"z":-420.5,"yaw":180.0}'
```

### `dim` values and normalization

Input is trimmed, then:

| sent | broadcast as |
|------|--------------|
| `overworld`, `minecraft:overworld` | `minecraft:overworld` |
| `nether`, `the_nether`, `minecraft:the_nether` | `minecraft:the_nether` |
| `end`, `the_end`, `minecraft:the_end` | `minecraft:the_end` |
| any other `namespace:path` | passed through unchanged |

Generic ids must have both parts non-empty, each ≤ 128 chars, using only
`a-z 0-9 _ - . /`. Anything else (no colon, uppercase, empty) → 400.

### Coordinate validity

Rejected with 400 unless all of: `x`, `y`, `z`, `yaw` finite (no NaN/Inf),
`|x| ≤ 40,000,000`, `|z| ≤ 40,000,000`, `-1024 ≤ y ≤ 4096`.

### Responses

| status | meaning |
|--------|---------|
| 204 No Content | accepted; broadcast to all `/ws/live` viewers |
| 401 | no token from a **remote** peer (`missing bearer token`), or a presented token not in the config (`unknown token`) — tokenless loopback requests pass only while the exemption applies (see above) |
| 403 | valid token, but body `player` doesn't match the token's player; or a tokenless request with a cross-origin `Origin` header |
| 400 | `unrecognized dim`, `coordinates out of range`, or a tokenless `player` name that fails the safe-character rule |
| 429 | per-player rate limit exceeded — slow down and keep going |

Unknown-token failures incur a server-side linear backoff **before** the 401
is sent: 100 ms × (consecutive failures + 1), capped at ~2.1 s. The counter is
server-global and resets on the next valid token, so don't hot-loop retries on
401 — fix the token. (A missing header 401 returns immediately.)

Malformed requests are rejected by the framework before auth runs: missing or
wrong `Content-Type` → 415, invalid JSON syntax → 400, valid JSON with a
missing field or wrong type → 422.

Any other path below `/ingest/` than the four exact routes in this document
(`position`, `region`, `preview`, `highlights`) is 404, whatever the method; a
non-POST to one of the four is 405 (404 on a server with a password, which
answers 404 to everything under `/ingest` but a POST to those four).

### Rate limit

Token bucket per validated player: **5 requests/s sustained, burst 10**. A
denied request consumes nothing — the bucket refills continuously. **Post at
~1 Hz per account**; that is what the viewer is tuned for, and 4+ accounts at
1/s each pass with plenty of headroom (the limit is per player, not global).

## Security model

- **Ingest tokens and the viewer session are separate capabilities.** Ingest
  requests bypass the viewer's cookie session entirely (exact route only); a
  leaked viewer password cannot inject data, and a leaked ingest token cannot
  view the map — it only authorizes that one player's uploads (position,
  regions, preview, highlights).
- **Loopback is trusted, the network is not.** The tokenless exemption keys
  off the TCP peer address (never a header, which anything can forge): only
  `127.0.0.1`/`::1` qualifies, and only while the server listens on loopback
  itself and has no password — under `--lan`, or with any password, there is
  no exemption and every client needs a token. Cross-origin browser requests
  are rejected even from loopback, so a hostile web page can't ride the
  exemption.
- **Behind a reverse proxy** every peer *is* loopback, and a password-less
  server's only other guard is a Host check that a proxy forwarding
  `Host: 127.0.0.1` passes: every visitor would be the local user, with the
  whole map, token minting, folder browsing and the merge tools. So a proxied
  server **must** have a password: run `xaerotools serve --password-file
  <path>` without `--lan` (it listens on `127.0.0.1` only) and point the proxy
  at `http://127.0.0.1:<port>`. `--lan` is only for a proxy on another
  machine, and it also opens the plain-HTTP port on every interface. The
  proxy must pass the browser's Host, port included, and the WebSocket
  upgrade — nginx:

  ```nginx
  proxy_set_header Host $http_host;
  proxy_http_version 1.1;
  proxy_set_header Upgrade $http_upgrade;
  proxy_set_header Connection "upgrade";
  proxy_set_header X-Forwarded-Proto $scheme;
  ```

  `$http_host`, not `$host`, which drops a non-default port. A proxy that
  rewrites Host gets 403 `cross-origin websocket rejected` on `/ws/live` (the
  viewer sits on `live: reconnecting…`) and 403 `cross-origin request
  rejected` on the viewer's writes; without Upgrade/Connection the handshake
  is 400. Caddy's `reverse_proxy 127.0.0.1:45746` needs nothing extra.
  `X-Forwarded-Proto: https` marks the session cookie `Secure`. ETag and
  If-None-Match must pass through (they do by default).
- **Plain HTTP.** There is no in-process TLS; the token crosses the wire in
  cleartext. Default bind is `127.0.0.1`. `--lan` (which requires
  `--password-file` or `--password`, protecting the *viewer*) binds
  `0.0.0.0`. Per ADR 007, beyond localhost or a trusted LAN you **must** put
  this behind a VPN (Tailscale) or a TLS reverse proxy. Never expose the raw
  port to the internet.
- **Connections.** Each non-loopback address may hold at most 64 open
  connections; a 65th is closed as soon as it is accepted. Accepted sockets
  use TCP keepalive (the OS default timers), so a peer that vanished is
  eventually dropped. A reverse proxy on another machine is one address, so
  everyone behind it shares those 64; loopback is exempt, which is why the
  proxy belongs on the server's own machine.
- Token comparison is constant-time-ish and failed lookups back off, but the
  real protections are the transport and keeping tokens out of argv, URLs and
  logs. Follow pos-sim's `--accounts-file` pattern: tokens read from a
  `0600` file, never passed as command-line arguments (argv is visible in
  `/proc/<pid>/cmdline` and shell history).

## The viewer side: `/ws/live` (informational)

You don't need this to send positions, but if you're building an alternative
viewer: `GET /ws/live` upgrades to a WebSocket that fans out every live event
as a JSON text frame. Browser clients must be same-origin (the `Origin` header
is checked against `Host`, so a proxy must forward the browser's Host — see
[Security model](#security-model)); non-browser clients that send no `Origin`
pass. On a server with a password (always under `--lan`) the upgrade requires
the viewer session cookie, and `/api/state` names no host paths:
`worlds[].root` is a key that changes on every restart plus the root's folder
name, and `mapPath`, `atlasDir` and `ingestDir` are null. Messages sent *to*
the socket are ignored. `v` is a monotonic sequence number. A socket that
falls behind the broadcast channel is not dropped: the server skips the
missed events and sends a `resync` frame instead — refresh your tile layers
in place when you see one. A viewer that reconnects, or gets `resync`,
should re-fetch `/api/state` too: a `state` event may be among the missed
ones.

`hb` — a heartbeat every 25 s while nothing else is being sent; carries no
data (`{"type":"hb"}`), so a client that has heard nothing for a minute knows
the socket is dead and reconnects.

`hello` — sent once on connect, the current roster (each entry is a full
`pos` object) and `now`, the server's clock in unix ms. The `t` values are on
that clock, so age a replayed marker as `now - t`, not from when the hello
arrived:

```json
{"type":"hello","players":[{"type":"pos","player":"Account1","dim":"minecraft:overworld",
 "x":123.5,"y":64.0,"z":-420.5,"yaw":180.0,"t":1750000000000}],"now":1750000004000,"v":42}
```

The roster holds at most 256 markers: a position from a new name at the cap
drops the marker with the oldest `t`, with a `player_removed` event.

`pos` — one player moved; `t` is server receive time, unix ms:

```json
{"type":"pos","player":"Account1","dim":"minecraft:overworld",
 "x":124.1,"y":64.0,"z":-419.9,"yaw":175.5,"t":1750000001000}
```

`player_removed` — a player was dropped from the roster (`DELETE
/api/players`, local-only: 403 `marker removal is local-only` on a server with
a password; or the roster cap above); remove the marker. The player returns
on their next position report:

```json
{"type":"player_removed","player":"Account1","v":43}
```

`tiles` — map tiles changed on disk; `w`/`d`/`m` are positional indexes into
`/api/state`, `layer` is `"surface"` or `"cave-N"`, `regions` is a list of
`[rx, rz]` pairs or `null` meaning "assume all" (lists over 512 collapse to
null), `deep:true` means overzoom (z<0) tiles were invalidated too. A change
to a map the server has not indexed (no zoomed-out tile of it requested since
the server started or last flushed its caches) always comes with
`deep:true`, and with `regions:null` when the server only saw its folder
change (poll mode, or after a watcher overflow):

```json
{"type":"tiles","w":0,"d":0,"m":0,"layer":"surface","regions":[[12,-34]],"deep":false,"v":43}
```

`db` — a XaeroPlus highlight DB changed; re-fetch its `/hl` tiles:

```json
{"type":"db","w":0,"db":"XaeroPlusNewChunks.db","v":44}
```

`state` — the world list changed; re-fetch `/api/state` (positional indexes
may have moved). Besides upload-driven rescans and root changes, the server
re-reads the served roots every 60 s for new or removed worlds, dimensions,
multiworlds, cave layers and XaeroPlus databases, so folders the game
creates show up without a restart. A rescan that only adds entries after the
existing ones keeps every cache and tile ETag; one that moves an existing
position starts over:

```json
{"type":"state","v":45}
```

## Reference client: `scripts/pos-sim.py`

Simulates accounts doing a random walk and posting at a configurable rate —
the way to test the whole seam without the game. Stdlib only.

```bash
# one token per account (a running server picks them up, no restart):
xaerotools tokens generate Account1
xaerotools tokens generate Account2

# one NAME=TOKEN per line:
printf 'Account1=%s\nAccount2=%s\n' "$T1" "$T2" > accounts.txt && chmod 600 accounts.txt

scripts/pos-sim.py --url http://127.0.0.1:45746 --accounts-file accounts.txt \
    --rate 1.0 --center 0,0 --speed 4.0 --dim-hop
```

`--rate` is posts/sec per account (default 1.0), `--speed` blocks/sec,
`--dim-hop` makes accounts occasionally switch dimension. It prints per-account
sent/error counts every 10 s and never prints tokens.

## POST /ingest/v1/region

Uploads one region file — the raw bytes of a client's `<rx>_<rz>.zip` or
`.xaero` exactly as Xaero's World Map saved it. The server rejects anything
that does not fully decode, then stores it twice under its ingest dir
(default: `ingest/` beside the config file, so
`~/.local/share/xaerotools/ingest/` or its platform equivalent;
`--ingest-dir` overrides):

- `players/<player>/world-map/<world>/…` — the uploaded bytes **verbatim**: a
  per-client backup of exactly what that account's game has mapped.
- `merged/world-map/<world>/…` — tile-merged across every uploader: where
  both sides have a tile, the **newer observation** wins (see
  [Which tiles win](#which-tiles-win)), so a client syncing a months-old map
  never overwrites fresher tiles; tiles only one side has survive.
  Re-encoded as 7.8, self-checked by decoding the result whole before the
  atomic rename.

Both trees are ordinary Xaero layouts and are served automatically as roots
(origin `ingest` in `/api/roots`, `ingestMerged` / `ingestPlayer` in
`/api/state`) — no restart, no manual root adding. The first upload of a new
world/dim/multiworld triggers a rescan; it runs after the 204, so the new
world can reach `/api/state` a moment later, announced by a `state` event.
After that the live watcher invalidates tiles per upload, so viewers see the
map grow in place. The ingest dir is the only place the server ever writes
region data; scanned roots stay read-only. Temp files left by uploads that
a crash or kill cut short are removed at the next start.

To play on the shared map, merge the `merged` tree into a game folder with
`xaerotools merge "<ingest dir>/merged" "<.minecraft>" -o OUT --apply` and
swap OUT's world folders in with the game closed. Add `--compat` for a game
older than 26.3 when anyone uploads from 26.3: a region first stored from
such a client keeps its 8.8 format. The README's
[Playing on the shared map in game](../README.md#playing-on-the-shared-map-in-game)
has the steps. A plain copy of the tree is not enough while the server runs: its
highlight databases can hold rows only in their `-wal`, which `merge`
includes in its snapshot.

### Request

```
POST /ingest/v1/region?world=Multiplayer_2b2t&dim=null&mw=mw$default&rx=12&rz=-34
Authorization: Bearer <token>        (remote; loopback may send X-XT-Player: <player> instead)
Content-Type: application/octet-stream
X-XT-Mtime: 1750000000000            (optional: the region file's mtime, unix ms)
```

A tokenless loopback upload identifies its player with the `X-XT-Player`
header (same safe-character rule as `world`). When a valid token is presented
the header is ignored — the token names the player. Tokenless with neither is
401.

`X-XT-Mtime` is when the client's game last wrote the file — send the file's
mtime. It becomes the backup copy's mtime and decides which side's tiles win
in the merged tree (below). Absent or unparsable means "now"; a value in the
future is clamped to the server's clock, so a wrong client clock cannot make
its tiles beat every later upload. A full-map sync of an old archive without
it would stamp every region as observed today.

Query parameters (all path segments exactly as they are named on the client's
disk):

| param  | meaning |
|--------|---------|
| `world` | world folder name, e.g. `Multiplayer_2b2t` (safe chars only: alphanumerics, space, `_-.$%()',+&@~`; no leading dot, max 128). A server started with `--ingest-alias FROM=TO` stores a `world` equal to FROM (exact, case-sensitive) under TO, before this rule is applied — so a FROM the rule refuses still works |
| `dim`  | world-map dimension folder: `null`, `DIM0`, `DIM-1`, `DIM1`, or an escaped custom id (`minecraft$worlds%2b2t%2b2t_1`) |
| `mw`   | multiworld folder: `mw$default`, `mw$-542221765`, `cm$converted`, legacy `mw<x>,<y>,<z>` |
| `rx` `rz` | region coordinates from the filename; abs value ≤ 100,000 |
| `cave` | optional cave layer number for a `caves/<n>/` region: -128..127, or -2147483648 (Xaero's full-column layer); anything else is 400 `cave layer out of range`. A server started with `--ingest-no-caves` refuses these with 403 — surface uploads only |

Body: the region file bytes, at most 32 MiB. Remember to URL-encode `$` as
`%24` (curl passes it through fine either way, but be strict in clients).

Working example — upload one region:

```bash
TOKEN=$(cat token.txt)
curl -sS -o /dev/null -w '%{http_code}\n' \
  -X POST 'http://127.0.0.1:45746/ingest/v1/region?world=Multiplayer_2b2t&dim=null&mw=mw%24default&rx=0&rz=0' \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/octet-stream' \
  --data-binary @'xaero/world-map/Multiplayer_2b2t/null/mw$default/0_0.zip'
```

### Which tiles win

A region file carries one mtime for all of its tiles, and the game re-stamps
a file it merely passes, so the server weighs the time per tile wherever it
can:

- An upload **older** than the merged file (`X-XT-Mtime` below its mtime)
  only fills tiles the merged file lacks — except the tiles this player
  changed since their previous upload, when this upload is newer than that
  one: where the merged file still holds exactly the player's previous tile,
  their change wins. Tiles carry no time of their own, so this also covers
  one case it should not: someone else's newer view of that very tile, if it
  is identical to the player's previous one.
- An upload **at least as new** (a tie counts as newer): when the server has
  this player's previous upload of the region (their backup), only the tiles
  that differ from it, or are new, win over the merged file; the player's
  other tiles only fill holes. Tiles are compared by content — block states,
  biomes, heights, overlays — whatever their palette order. A player's first
  upload of a region, or one whose backup is truncated or does not decode,
  counts whole as the newer observation.
- The merged file's mtime is the newest observation it holds, and it is what
  every cache keys on. When an upload changes the file's content, the file
  is rewritten and stamped with the upload's time, or 1 ms past its previous
  mtime when the upload brings nothing newer (an older upload that filled
  holes), so the change is never hidden behind an unchanged time. That step
  is lost on filesystems with coarser mtimes (FAT, ext3, HFS+). When the
  content would not change, the file is left alone; only its mtime moves
  forward, to the upload's time, if the upload is a newer observation. An
  upload whose tiles all equal the player's previous upload is not one.
- The backup is written after the merged file, so a failed merge (500)
  leaves the previous backup in place for the retry. An upload older than the
  backup (an old copy of the map) does not replace it, so "previous upload"
  above always means the player's newest. Re-sending the same
  bytes with the same `X-XT-Mtime` writes nothing and produces no `tiles`
  event.

### Responses

| status | meaning |
|--------|---------|
| 204 No Content | validated, merged, backed up (each file left as it was if the upload changed nothing in it) |
| 401 | as for position (same tokens, same backoff): no token from a remote peer, or an unknown one. The token is wrong, not the region — **keep the region and pause**, then try again; the reference client waits 30 s, or less if its connection settings change |
| 403 | a token whose player name is not filesystem-safe, or a `cave=N` upload when the server runs `--ingest-no-caves` (the body says so: stop sending cave layers to this server) — drop the region, retrying cannot help |
| 400 | bad `world`/`dim`/`mw` name (the `world` text names `--ingest-alias`), coordinates or cave layer out of range, an empty body, or a body that does not decode as a region. `region is truncated — retry after the file settles` (also for a zip cut short) means the client caught the game mid-write: retry after the file settles. `region does not decode: no complete chunk record` and other decode errors will not improve — drop the region |
| 413 | body over 32 MiB (auth and the rate limit run before the body is read, so a rejected request never buffers it) |
| 429 | rate limited — slow down and keep going |
| 500 | the server failed to store it — e.g. `merge self-check: …` (the re-encoded merge did not read back whole) or `read <path>: …` on the existing merged file; the merged file is left as it was. Retry a few times, then give up on the region |

At most 4 uploads are stored at a time server-wide, after their bodies are
read; others wait their turn (no status for it). Uploads of different
regions merge in parallel; uploads of one region are serialized across
players.

### Rate limit and client behaviour

Token bucket per player: **10 uploads/s sustained, burst 20** (separate from
the position bucket). Clients should:

- upload a region only after its mtime has settled for a few seconds (Xaero
  writes temp + rename, but a slow save can still be caught mid-flight —
  the truncated-region 400 exists exactly for that; re-read and retry, but
  a file that has not changed for a minute is truncated on disk and should
  be dropped);
- treat a transport failure (refused, timed out, reset) as the server being
  away, not as a fault of the region: keep it at the head of the queue and
  back off (the reference client waits 5 s, doubling up to 60 s) without
  counting it as a try. 5xx and 408 are counted: give up after a few tries
  (the reference client: 5), since the server fails some regions every time;
- never upload names that are not live regions: skip `cache*/` dirs,
  `<version>_backup_<n>/` dirs, `*.temp`, `*.outdated`, `*.sync-conflict-*`
  — only `<rx>_<rz>.zip|.xaero` directly in a layer dir;
- throttle a full-map sync to a few uploads per second and honour 429 with
  backoff. A full sync is only needed once per server; after that the
  incremental watch keeps the remote map current.

The security model above applies unchanged: same bearer tokens, plain HTTP,
LAN/VPN only — for the homelab-across-the-internet case (a friend feeding
your server), put the port behind a VPN (Tailscale) or a TLS reverse proxy
and never expose it raw.

## POST /ingest/v1/preview

Streams a coarse live preview of terrain the client is *seeing right now* —
before Xaero has saved anything to disk. Xaero holds a freshly-mapped region
dirty in memory for up to 60 s (`SAVE_TIME`), so region uploads are
authoritative but never instant; this channel is what makes the shared map
move with the player. The server keeps the chunks in a bounded in-memory
canvas per dimension (nothing is written to disk; a restart starts blank),
serves them as the `/preview/{dim}/{z}/{x}/{y}` tile layer, and lets the real
imagery replace them:

- About 2.5 s after a region upload is stored, the server drops the preview
  chunks the **uploaded file** holds a tile for (one tile is one chunk);
  chunks of that region the file lacks stay. So does a chunk whose latest
  batch reached the server after the upload's body was read: it shows newer
  terrain than the file. Only surface uploads, and `cave=-2147483648` in
  `DIM-1` (the roof-less Nether the preview depicts), evict; other cave
  layers do not. An upload that changed nothing on disk still evicts.
- A chunk no batch has sent again for 30 minutes is dropped, whether or not a
  region upload ever covered it; every batch that carries it restarts its
  30 minutes. The server sweeps once a minute.
- A canvas holds at most 300,000 chunks (~160 MB); at the cap the chunk sent
  longest ago goes. At most 16 dimensions have a canvas: a batch for a new
  one drops an empty canvas first, then the non-vanilla canvas whose last
  batch is oldest — the overworld, the Nether and the End are never dropped.

Position and preview are **per server, not per world**: neither carries a
world, preview canvases are keyed by dimension alone, and a region upload for
any world evicts the matching chunks of that dimension's canvas. A client
should send position and preview only while it is on the shared game server
(the reference client's `game-server` setting does this).

### Request

```
POST /ingest/v1/preview?dim=overworld
Authorization: Bearer <token>        (remote; loopback may send X-XT-Player: <player> instead)
Content-Type: application/octet-stream
```

`dim` takes the same values as position ingest and is normalized the same
way. Auth is identical to the other ingest routes.

Body (all integers little-endian):

```
"XTPV"  u8 version = 1  u16 count            (1 ≤ count ≤ 256)
then count × {
  i32 cx  i32 cz                             (chunk coordinates)
  512 bytes: 16×16 RGB565 pixels, row-major  (index = z*16 + x)
}
```

Pixel value `0x0000` means "nothing visible in this column" and renders
transparent — clients that need to send true black should nudge it to any
non-zero value (e.g. `0x0841`). Chunks that are entirely empty should not be
sent at all.

### Responses

204 accepted (a `preview` event is broadcast); 400 for a malformed batch,
bad count, bad `dim` or out-of-range chunk coordinates; 413 for a body larger
than 256 chunks (checked before auth); 401/403/429 as for position ingest
(rate: **4 batches/s sustained, burst 8** per player — batch up to 256 chunks
per POST instead of posting often).

### Client behaviour

- Re-send a chunk only when its pixels changed; treat a non-204 as "not
  sent" and let the next sweep retry it. A chunk the player keeps looking at
  should still be re-sent within 30 minutes, or it expires.
- On 401 or 403, stop sweeping for a while instead of re-sending every
  second (the reference client rests 5 minutes, or until its connection
  settings change).
- The reference implementation is the companion addon's `PreviewScanner`:
  sweeps a radius around the player each second with a per-tick budget,
  hashes each chunk's pixels, batches changes, and commits its sent-state
  only on 204.

### The `preview` and `resync` events

`preview` — the canvas changed inside these regions (also emitted when a
region upload evicts preview chunks, and once per dimension when the
30-minute sweep drops some). `dim` is the normalized resource key; viewers
re-fetch the `/preview` tiles intersecting `regions`. `regions` is `null`
when every tile of that dimension should be re-fetched: an expiry sweep over
more than 512 regions, or a canvas dropped to make room for another
dimension:

```json
{"type":"preview","dim":"minecraft:overworld","regions":[[12,-34]],"v":46}
```

`resync` — this socket lagged and missed broadcasts; refresh all tile layers
in place (do **not** clear them — re-fetch and swap):

```json
{"type":"resync"}
```

## POST /ingest/v1/highlights

Shares the chunks XaeroPlus finds — new chunks by either detection and their
inverses, old/modern chunks, portals, old biomes, breadcrumb trails — with a
server that keeps its **own** database of them. The server merges the rows
into `merged/world-map/<world>/XaeroPlus<Kind>.db` under its ingest dir, which
is already served as a map root, so they appear as the ordinary highlight
overlay for that world. The file stays a valid XaeroPlus v2 database, but
while the server runs, rows can still sit in its `-wal` beside it, which a
plain copy leaves behind. To put it into a game instance, take it through
`xaerotools merge` (the shared tree, see region ingest) or
`xaerotools db-merge <game's copy>.db <server's copy>.db -o OUT.db --apply`,
which read the WAL rows too, or stop the server before copying it.

When the merged world has no folder for the batch's dimension yet, the server
creates one after the rows are stored (`null`, `DIM-1`, `DIM1`, or the escaped
custom id), so the dimension, and with it the overlay, appears in
`/api/state` even for a world that has only highlights. Its map tiles stay
empty until a region of it is uploaded. Nothing is created when a folder for
that dimension already exists under another name (such as `DIM0`) or the key
does not name a dimension folder (`mw:default`, `a:b:c`, a leading dot).

Only rows travel, never the database. A real one runs to gigabytes and carries
no index on `foundTime`, so neither uploading nor rescanning it is affordable;
a client streams what it has found since its last accepted batch instead.

**Remote servers only.** A server on the same machine as the game already
reads those databases through a scanned root, and a second copy of the same
data would diverge from the first. Uploads that came in through the tokenless
loopback exemption are refused with 403 (a token-authenticated client is a
remote one, even when a proxy makes it look like a loopback peer), and a
client should not offer the feature when its server URL is local.

### Request

```
POST /ingest/v1/highlights?world=Multiplayer_2b2t&db=XaeroPlusNewChunks.db&dim=minecraft:overworld
Authorization: Bearer <token>
Content-Type: application/octet-stream
```

- `world` — the world folder the rows belong to, as in region ingest
  (`--ingest-alias` applies here too).
- `db` — the database file name, one of the nine timestamp-valued highlight
  databases: `XaeroPlusNewChunks.db`, `XaeroPlusNewChunksLiquidInverse.db`,
  `XaeroPlusPaletteNewChunks.db`, `XaeroPlusPaletteNewChunksInverse.db`,
  `XaeroPlusOldChunks.db`, `XaeroPlusModernChunks.db`, `XaeroPlusPortals.db`,
  `XaeroPlusOldBiomes.db`, `XaeroPlusBreadcrumbs.db`.

  `XaeroPlusLavaColumns.db` is **not** syncable and will be refused. Its value
  column is a lava-column height, not a first-sighting time, so the watermark
  every client pages by would order it by lava depth and drop nearly every
  row. Size is not the criterion — only rows found since the client's last
  sweep travel, so a database that is gigabytes on disk still streams a
  handful of rows a minute.
- `dim` — the dimension resource key (`minecraft:the_nether`), which is also
  the table name in the v2 schema.

Body (all integers little-endian):

```
"XTHL"  u8 version = 1  u16 count            (count ≤ 4096)
then count × {
  i32 x  i32 z                               (CHUNK coordinates)
  i64 foundTime                              (epoch ms of first sighting)
}
```

A `foundTime` below 1262304000000 (2010-01-01 UTC) is not a sighting time:
one such row rejects the whole batch.

### Responses

204 accepted; 400 for a malformed batch, an unsyncable `db`, a bad `world`
or `dim`, out-of-range chunk coordinates, or `foundTime out of range`; 403
when the request used the loopback exemption (see above); 415 for a
tokenless request without the JSON/octet-stream content type, as on every
route; 401 when the token is missing or unknown, as for position ingest; 413
for a body over the 4096-row batch size; 429 over the rate limit (**4
batches/s sustained, burst 12** per player — a batch holds 4096 rows). The
burst clears a full sweep of all nine databases, so a client may send them
back to back. A 500 `mkdir <path>: …` means the rows are stored but the
dimension folder could not be made; a retry is harmless.

Rows merge by first sighting: the **oldest** `foundTime` for a chunk wins, so
re-sending a row the server already has is harmless and changes nothing.

### Client behaviour

- Keep a watermark per (world, db, dimension) and send only rows above it.
  Start it at the current time the first time a database is seen — walking the
  history is what this endpoint exists to avoid.
- Advance the watermark only on 204, so a failed batch retries.
- Stop for the session on 403 or 404: the first means the server is not remote,
  the second that it predates this endpoint. Neither improves on retry. A 400
  will not improve either: pause that database. A 401
  is the token, not the endpoint — stop until the token setting changes, and
  don't hot-loop it, because the backoff it triggers is server-global.
- Read each module's cache *field* rather than its public
  `getHighlightsState`: modules that own both a detection and its inverse
  (`LiquidNewChunks`, `PaletteNewChunks`, `OldChunks`) resolve that method
  through the user's render toggle and would hand back whichever of the two is
  currently being drawn.
- A module the user has disabled has an empty cache, so nothing is sent for
  it. Syncing the whole list needs no per-module setting.
- The reference implementation is the companion addon's `HighlightSync`, which
  reads XaeroPlus's in-memory find cache on the client tick rather than its
  database.
