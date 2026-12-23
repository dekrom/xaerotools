//! Chunk-highlight ingest — the server's own XaeroPlus database.
//!
//! `POST /ingest/v1/highlights` takes rows a client's XaeroPlus has just
//! found — new chunks (both detections and their inverses), old/modern chunks,
//! portals, old biomes, breadcrumb trails — and merges them into a database
//! the server owns, under `merged/world-map/<world>/XaeroPlus<Kind>.db`. That
//! tree is already served as a map root, so the rows show up as the ordinary
//! highlight overlay for that world, and the file stays a valid XaeroPlus v2
//! database: it can be copied straight back into a game instance.
//!
//! Only rows travel, never the database. The real ones run to gigabytes and
//! carry no index on `foundTime`, so neither uploading nor rescanning them is
//! affordable; the client reads XaeroPlus's in-memory cache instead and sends
//! what it has found since the last batch (see `docs/INGEST.md`).
//!
//! **Remote servers only.** A server sharing a machine with the game is
//! already reading that instance's live databases through a scanned root, and
//! feeding its own copy back would be a second, diverging map of the same
//! data — so uploads from loopback are refused, and the addon does not offer
//! the feature when its server URL is local.
//!
//! Merge rule is `xaero-db`'s: oldest `foundTime` wins, because it is the
//! first-sighting time and the older sighting is the true one. (The
//! height-valued LavaColumns database merges the other way, which is why it
//! is not one of the syncable kinds.)
//!
//! Batch wire format (little-endian), Content-Type application/octet-stream:
//!   "XTHL" u8 version=1 u16 count, then count x { i32 x, i32 z, i64 foundTime }
//! with x/z in CHUNK coordinates.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::{Connection, OpenFlags};
use xaero_core::naming::Dimension;

use crate::ingest::{safe_segment, BAD_WORLD_NAME};
use crate::live::{bucket_allow, Bucket};
use crate::{now_ms, AppState};

/// Rows per batch. 4096 x 16 B keeps a batch under 64 KB, which is more than
/// a client finds between two sweeps even flying a highway.
pub(crate) const BATCH_MAX: usize = 4096;
/// 4 magic + 1 version + 2 count + BATCH_MAX rows.
pub(crate) const HIGHLIGHT_BODY_MAX: usize = 7 + BATCH_MAX * 16;
/// Uploads per second per player. A client sweeps every syncable database it
/// has rows for in one pass, so the burst has to clear a full sweep
/// (`SYNCABLE.len()`) or the tail of every pass would 429 and retry forever.
const RATE_PER_SEC: f64 = 4.0;
const RATE_BURST: f64 = 12.0;
/// |x|/|z| cap in chunks: the world border with slack.
const CHUNK_COORD_CAP: u32 = 2_600_000;
/// 2010-01-01 in unix ms, before any server this can map. A `foundTime`
/// below it is a broken clock or a zeroed field, and under oldest-wins it
/// would beat every true sighting of that chunk forever.
const FOUND_TIME_MIN: i64 = 1_262_304_000_000;

/// The databases a client may sync: every known highlight module whose value
/// column is a **timestamp**.
///
/// That is the whole rule, and it is not stylistic. A client pages its finds
/// by a watermark — "send everything with a `foundTime` above the last one the
/// server took" — which is a comparison on wall-clock time. `LavaColumns`
/// stores a column *height* in that column, so a watermark over it would mean
/// "send every chunk with lava taller than the tallest one you have", which
/// pages nothing and drops the rest on the floor. It is excluded here, and
/// `syncable_databases_are_all_timestamp_valued` keeps it that way.
///
/// Size is not the criterion. Only rows found since the client's last sweep
/// travel, so a multi-gigabyte database on disk still streams a handful of
/// rows a minute; the history in it is seeded out of band, never uploaded.
pub(crate) const SYNCABLE: &[&str] = &[
    "XaeroPlusNewChunks.db",
    "XaeroPlusNewChunksLiquidInverse.db",
    "XaeroPlusPaletteNewChunks.db",
    "XaeroPlusPaletteNewChunksInverse.db",
    "XaeroPlusOldChunks.db",
    "XaeroPlusModernChunks.db",
    "XaeroPlusPortals.db",
    "XaeroPlusOldBiomes.db",
    "XaeroPlusBreadcrumbs.db",
];

#[derive(serde::Deserialize, Clone)]
pub(crate) struct HighlightQuery {
    world: String,
    db: String,
    dim: String,
}

/// A dimension resource key, which is also the v2 table name. XaeroPlus writes
/// `minecraft:overworld` and friends; a modded dimension is any namespaced id.
fn safe_dim_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.contains(':')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ":_-./".contains(c))
}

fn validate(q: &HighlightQuery) -> Result<(), &'static str> {
    if !safe_segment(&q.world) {
        return Err(BAD_WORLD_NAME);
    }
    if !SYNCABLE.contains(&q.db.as_str()) {
        return Err("that database is not syncable");
    }
    if !safe_dim_key(&q.dim) {
        return Err("bad dimension key");
    }
    Ok(())
}

/// One parsed row: chunk coordinates and the value the module stored.
pub(crate) type HighlightRow = (i32, i32, i64);

pub(crate) fn parse_batch(body: &[u8]) -> Result<Vec<HighlightRow>, &'static str> {
    if body.len() < 7 || &body[0..4] != b"XTHL" {
        return Err("bad magic");
    }
    if body[4] != 1 {
        return Err("unsupported batch version");
    }
    let count = u16::from_le_bytes([body[5], body[6]]) as usize;
    if count > BATCH_MAX {
        return Err("too many rows");
    }
    if body.len() != 7 + count * 16 {
        return Err("batch length does not match its count");
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let o = 7 + i * 16;
        let x = i32::from_le_bytes([body[o], body[o + 1], body[o + 2], body[o + 3]]);
        let z = i32::from_le_bytes([body[o + 4], body[o + 5], body[o + 6], body[o + 7]]);
        let v = i64::from_le_bytes([
            body[o + 8],
            body[o + 9],
            body[o + 10],
            body[o + 11],
            body[o + 12],
            body[o + 13],
            body[o + 14],
            body[o + 15],
        ]);
        // unsigned_abs, because i32::MIN.abs() overflows — and a client that
        // sends it is exactly the one this check exists for.
        if x.unsigned_abs() > CHUNK_COORD_CAP || z.unsigned_abs() > CHUNK_COORD_CAP {
            return Err("chunk coordinates out of range");
        }
        if v < FOUND_TIME_MIN {
            return Err("foundTime out of range");
        }
        out.push((x, z, v));
    }
    Ok(out)
}

/// Path of the server-owned database for one world.
pub(crate) fn db_path(ingest_dir: &Path, world: &str, db: &str) -> PathBuf {
    ingest_dir
        .join("merged")
        .join("world-map")
        .join(world)
        .join(db)
}

/// Opens (creating if needed) the server's copy and brings it to XaeroPlus's
/// v2 shape, so the file is one a game instance would accept verbatim.
///
/// Also reports whether this call had to create the dimension's table, which
/// the caller needs: readers snapshot the table list when they open, so one
/// already cached would keep answering "no such dimension" for the new table.
fn open_v2(path: &Path, table: &str) -> Result<(Connection, bool), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    // WAL matches what XaeroPlus writes, and keeps the read-only handle the
    // highlight tiles hold from blocking these writes.
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .map_err(|e| e.to_string())?;
    let existed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS metadata (id INTEGER PRIMARY KEY, version INTEGER); \
         INSERT OR REPLACE INTO metadata (id, version) VALUES (0, 2); \
         CREATE TABLE IF NOT EXISTS {t} (x INTEGER, z INTEGER, foundTime INTEGER, \
         PRIMARY KEY (x, z)) WITHOUT ROWID;",
        t = xaero_db::quote_ident(table),
    ))
    .map_err(|e| e.to_string())?;
    Ok((conn, !existed))
}

/// The world-map folder of dimension key `dim`, when the scanner would list
/// that folder as this same dimension. Keys such as `mw:default` (a
/// multiworld-looking `mw$default`) or `a:b:c` (read back as `a:b$c`) have
/// none.
fn dim_folder(dim: &str) -> Option<String> {
    let parsed = match dim {
        "minecraft:overworld" => Dimension::Overworld,
        "minecraft:the_nether" => Dimension::Nether,
        "minecraft:the_end" => Dimension::End,
        other => Dimension::Custom(other.to_string()),
    };
    let folder = parsed.to_worldmap_folder(true);
    let round_trips = safe_segment(&folder)
        && Dimension::from_worldmap_folder(&folder).is_some_and(|d| d.resource_key() == dim);
    round_trips.then_some(folder)
}

/// Gives the merged world a folder for dimension `dim` unless it already has
/// one under any name. A highlight tile is addressed through the world's
/// dimension list, and a dimension only enters that list as a folder; region
/// uploads fill it in later.
fn ensure_dim_folder(world_dir: &Path, folder: &str, dim: &str) -> Result<(), String> {
    let entries =
        std::fs::read_dir(world_dir).map_err(|e| format!("read {}: {e}", world_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {}: {e}", world_dir.display()))?;
        if entry.path().is_dir()
            && Dimension::from_worldmap_folder(&entry.file_name().to_string_lossy())
                .is_some_and(|d| d.resource_key() == dim)
        {
            return Ok(());
        }
    }
    let dir = world_dir.join(folder);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))
}

/// Upserts one batch, then creates `dim_folder` in the world when it has no
/// folder of the batch's dimension. Returns how many rows were new or moved
/// the value, and whether the dimension's table had to be created.
fn store_rows(
    ingest_dir: &Path,
    lock: &std::sync::Mutex<()>,
    q: &HighlightQuery,
    rows: &[HighlightRow],
    dim_folder: Option<&str>,
) -> Result<(usize, bool), (StatusCode, String)> {
    let path = db_path(ingest_dir, &q.world, &q.db);
    let prefers_max = xaero_db::highlight_semantics(&q.db).prefers_max();
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, made_table) = open_v2(&path, &q.dim).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("open {}: {e}", q.db),
        )
    })?;
    let sql = format!(
        "INSERT INTO {t} (x, z, foundTime) VALUES (?1, ?2, ?3) \
         ON CONFLICT(x, z) DO UPDATE SET foundTime = {agg}(foundTime, excluded.foundTime) \
         WHERE foundTime != {agg}(foundTime, excluded.foundTime)",
        t = xaero_db::quote_ident(&q.dim),
        agg = if prefers_max { "MAX" } else { "MIN" },
    );
    let changed = (|| -> Result<usize, rusqlite::Error> {
        let tx = conn.unchecked_transaction()?;
        let mut n = 0usize;
        {
            let mut stmt = tx.prepare(&sql)?;
            for (x, z, v) in rows {
                n += stmt.execute((x, z, v))?;
            }
        }
        tx.commit()?;
        Ok(n)
    })()
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")))?;
    if let (Some(folder), Some(world_dir)) = (dim_folder, path.parent()) {
        ensure_dim_folder(world_dir, folder, &q.dim)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    Ok((changed, made_table))
}

/// Whether the world list already carries this database under the merged root,
/// i.e. whether a rescan would still have anything to tell the viewer.
///
/// Takes the read guard and drops it before returning, so the caller can hold
/// the rescan gate across an await without carrying a `std` guard into it.
fn db_known(st: &AppState, q: &HighlightQuery) -> bool {
    let root = crate::canon(&st.ingest_dir.join("merged"));
    st.worlds.read().unwrap().iter().any(|we| {
        we.root == root
            && crate::ingest::same_world_folder(&we.world.id, &q.world)
            && we.world.databases.iter().any(|d| d == &q.db)
    })
}

/// Whether the world list carries a folder of this dimension in the merged
/// world — what the viewer addresses the dimension's highlight tiles by.
fn dim_known(st: &AppState, q: &HighlightQuery) -> bool {
    let root = crate::canon(&st.ingest_dir.join("merged"));
    st.worlds.read().unwrap().iter().any(|we| {
        we.root == root
            && crate::ingest::same_world_folder(&we.world.id, &q.world)
            && we.world.dims.iter().any(|d| {
                d.dimension
                    .as_ref()
                    .is_some_and(|d| d.resource_key() == q.dim)
            })
    })
}

// --------------------------------------------- POST /ingest/v1/highlights --

pub(crate) async fn ingest_highlights(
    State(st): State<Arc<AppState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(mut q): Query<HighlightQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let declared = headers.get("x-xt-player").and_then(|v| v.to_str().ok());
    let auth = match crate::live::ingest_player(&st, &headers, peer, declared).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    // The whole point of the channel is a server that is *not* this instance's
    // machine. Locally the server already reads the live databases through a
    // scanned root, so accepting a copy would fork the same data in two. "Local"
    // is the tokenless loopback exemption, not the peer address: a client that
    // authenticated with a token is a remote one even when a reverse proxy on
    // this box makes it look like a loopback peer.
    if auth.local {
        return (
            StatusCode::FORBIDDEN,
            "highlight sync is for remote servers — this one already reads your local databases",
        )
            .into_response();
    }
    let player = auth.player;
    st.ingest.alias_world(&mut q.world);
    if let Err(msg) = validate(&q) {
        return (StatusCode::BAD_REQUEST, msg).into_response();
    }
    if body.len() > HIGHLIGHT_BODY_MAX {
        return (StatusCode::PAYLOAD_TOO_LARGE, "batch too large").into_response();
    }
    let rows = match parse_batch(&body) {
        Ok(r) => r,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    {
        let mut rate = crate::lock_ok(&st.ingest.hl_rate);
        let bucket = rate
            .entry(player.clone())
            .or_insert_with(|| Bucket::new(RATE_BURST, now_ms()));
        if !bucket_allow(bucket, now_ms(), RATE_PER_SEC, RATE_BURST) {
            return (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
        }
    }
    if rows.is_empty() {
        return StatusCode::NO_CONTENT.into_response();
    }

    // Decided by the world list, not by the file: a first batch whose request
    // died before its rescan leaves a database on disk that the list still
    // lacks, and every later batch has to make up for it.
    let folder = dim_folder(&q.dim);
    let dim_listed = folder.is_none() || dim_known(&st, &q);
    let known = dim_listed && db_known(&st, &q);
    let create = if dim_listed { None } else { folder.clone() };
    let st2 = st.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let out = store_rows(
            &st2.ingest_dir,
            &st2.ingest.hl_lock,
            &q,
            &rows,
            create.as_deref(),
        );
        (out, q)
    })
    .await;
    let (stored, q) = match stored {
        Ok(v) => v,
        Err(e) => {
            eprintln!("highlights: store task failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "store task failed").into_response();
        }
    };
    let (changed, made_table) = match stored {
        Ok(v) => v,
        Err((code, msg)) => return (code, msg).into_response(),
    };

    if made_table {
        // A reader caches the table list it saw when it opened, so the first
        // rows for a dimension the file did not have yet would be invisible
        // until something else rescanned — fly to the nether and its overlay
        // stays blank for the rest of the session. Drop the cached handles for
        // this database (any world's copy of it: reopening one is cheap).
        // Unconditional, including for a file this call created: a sibling
        // upload's rescan can publish the new database between its creation
        // and this table's commit, and a tile served in that window leaves
        // behind exactly such a stale handle.
        crate::lock_ok(&st.dbs).retain(|(_, name), _| name != &q.db);
    }

    // A database or dimension the world did not list is a new overlay: the
    // world list has to grow before the viewer can ask for its tiles.
    // Re-checked under the gate, not merely serialized behind it — a client
    // sweeps every syncable database in one pass, so a fresh merged tree
    // draws a burst of unknown uploads that has to cost one rescan between
    // them, not one each. Same shape as the region path's `layer_known`.
    let mut rescanned = false;
    if !known {
        rescanned = crate::ingest::rescan_for_upload(&st, || {
            !db_known(&st, &q) || (folder.is_some() && !dim_known(&st, &q))
        })
        .await;
    }
    if !rescanned && changed > 0 {
        // Our own write, announced directly rather than waiting on inotify —
        // the same shortcut region uploads take. A rescan already told every
        // viewer; a *coalesced* one told them about the file but not about
        // rows committed after it, so those uploads announce for themselves.
        let _ = st.live.fs_tx.send(crate::live::FsEvent::Path(db_path(
            &st.ingest_dir,
            &q.world,
            &q.db,
        )));
        st.live.seq.fetch_add(1, Ordering::Relaxed);
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(rows: &[HighlightRow]) -> Vec<u8> {
        let mut b = vec![b'X', b'T', b'H', b'L', 1];
        b.extend_from_slice(&(rows.len() as u16).to_le_bytes());
        for (x, z, v) in rows {
            b.extend_from_slice(&x.to_le_bytes());
            b.extend_from_slice(&z.to_le_bytes());
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    }

    #[test]
    fn parses_valid_batches_and_rejects_junk() {
        let rows = vec![
            (1, -2, 1_700_000_000_000i64),
            (-2_600_000, 2_600_000, FOUND_TIME_MIN),
        ];
        assert_eq!(parse_batch(&batch(&rows)).unwrap(), rows);
        assert!(parse_batch(b"nope").is_err());
        let mut short = batch(&rows);
        short.truncate(short.len() - 1);
        assert!(parse_batch(&short).is_err());
        let mut wrong_version = batch(&rows);
        wrong_version[4] = 2;
        assert!(parse_batch(&wrong_version).is_err());
        // Coordinates past the world border are a broken client, not data.
        let t = 1_700_000_000_000i64;
        assert!(parse_batch(&batch(&[(9_000_000, 0, t)])).is_err());
        assert!(parse_batch(&batch(&[(i32::MIN, 0, t)])).is_err());
        // A zeroed or 1970 clock would win oldest-wins against every real
        // sighting forever.
        for v in [0, -5, 5_000, FOUND_TIME_MIN - 1] {
            assert!(parse_batch(&batch(&[(1, 1, v)])).is_err(), "foundTime {v}");
        }
    }

    #[test]
    fn a_dimension_folder_is_made_only_for_a_key_the_scanner_reads_back() {
        assert_eq!(dim_folder("minecraft:overworld").as_deref(), Some("null"));
        assert_eq!(dim_folder("minecraft:the_nether").as_deref(), Some("DIM-1"));
        assert_eq!(
            dim_folder("minecraft:worlds/2b2t/2b2t_1").as_deref(),
            Some("minecraft$worlds%2b2t%2b2t_1")
        );
        // A multiworld-looking folder, a second colon, a hidden folder.
        for key in ["mw:default", "a:b:c", ".a:b"] {
            assert_eq!(dim_folder(key), None, "{key}");
        }

        let dir = std::env::temp_dir().join(format!("xt-hl-dims-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lock = std::sync::Mutex::new(());
        let q = |dim: &str| HighlightQuery {
            world: "W".into(),
            db: "XaeroPlusPortals.db".into(),
            dim: dim.into(),
        };
        let t = 1_700_000_000_000i64;
        let world = dir.join("merged/world-map/W");
        store_rows(
            &dir,
            &lock,
            &q("minecraft:the_nether"),
            &[(1, 1, t)],
            Some("DIM-1"),
        )
        .unwrap();
        assert!(world.join("DIM-1").is_dir());
        // An overworld folder under XaeroPlus's other name is that dimension.
        std::fs::create_dir(world.join("DIM0")).unwrap();
        store_rows(
            &dir,
            &lock,
            &q("minecraft:overworld"),
            &[(1, 1, t)],
            Some("null"),
        )
        .unwrap();
        assert!(!world.join("null").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn syncable_databases_are_all_timestamp_valued() {
        // The client pages by a watermark over this column, so a height-valued
        // database (LavaColumns) can never be in the list. See SYNCABLE.
        for db in SYNCABLE {
            assert!(
                !xaero_db::highlight_semantics(db).prefers_max(),
                "{db} is not timestamp-valued and cannot be paged by a watermark"
            );
            assert!(
                xaero_db::highlight_db_info(db).is_some(),
                "{db} has no palette entry, so the viewer could not label or colour it"
            );
        }
        assert!(!SYNCABLE.contains(&"XaeroPlusLavaColumns.db"));
    }

    #[test]
    fn every_timestamp_valued_module_is_syncable() {
        // The regression this guards is the one that shipped: SYNCABLE drifted
        // behind HL_PALETTE, so a client streaming PaletteNewChunks (and five
        // others) got 400, set that source `unavailable` for the whole session
        // and never retried. The overlay was not "stale" on a remote server —
        // its rows had never once arrived. Anything the viewer can colour and
        // label, and that pages by a timestamp, has to be accepted here.
        for info in xaero_db::HL_PALETTE {
            if info.semantics.prefers_max() {
                continue; // LavaColumns stores a height; a watermark cannot page it
            }
            assert!(
                SYNCABLE.iter().any(|db| {
                    xaero_db::highlight_db_info(db).map(|e| e.pattern) == Some(info.pattern)
                }),
                "{} is timestamp-valued but missing from SYNCABLE — a client's finds \
                 for it would be rejected with 400 and dropped for the session",
                info.label
            );
        }
    }

    #[test]
    fn query_validation_matches_the_syncable_set() {
        let q = |db: &str, dim: &str| HighlightQuery {
            world: "Multiplayer_2b2t".into(),
            db: db.into(),
            dim: dim.into(),
        };
        assert!(validate(&q("XaeroPlusNewChunks.db", "minecraft:overworld")).is_ok());
        assert!(validate(&q("XaeroPlusOldChunks.db", "minecraft:the_nether")).is_ok());
        assert!(validate(&q("XaeroPlusBreadcrumbs.db", "minecraft:overworld")).is_ok());
        assert!(validate(&q("XaeroPlusPaletteNewChunks.db", "minecraft:overworld")).is_ok());
        // Height-valued databases stay out — a timestamp watermark cannot page
        // them — and so does anything not in the allowlist at all.
        assert!(validate(&q("XaeroPlusLavaColumns.db", "minecraft:overworld")).is_err());
        assert!(validate(&q("XaeroPlusDrawing.db", "minecraft:overworld")).is_err());
        // A table name has to be a namespaced key, not a path or an injection.
        assert!(validate(&q("XaeroPlusPortals.db", "overworld")).is_err());
        assert!(validate(&q("XaeroPlusPortals.db", "a\"; DROP TABLE x; --")).is_err());
    }

    #[test]
    fn merges_oldest_sighting_and_writes_a_v2_database() {
        let dir = std::env::temp_dir().join(format!("xt-hl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lock = std::sync::Mutex::new(());
        let q = HighlightQuery {
            world: "Multiplayer_2b2t".into(),
            db: "XaeroPlusNewChunks.db".into(),
            dim: "minecraft:overworld".into(),
        };
        // The first write of a dimension creates its table; later ones do not.
        assert_eq!(
            store_rows(&dir, &lock, &q, &[(5, 6, 2000)], None).unwrap(),
            (1, true)
        );
        // Older sighting of the same chunk wins; the newer one changes nothing.
        assert_eq!(
            store_rows(&dir, &lock, &q, &[(5, 6, 1000)], None).unwrap(),
            (1, false)
        );
        assert_eq!(
            store_rows(&dir, &lock, &q, &[(5, 6, 3000)], None).unwrap(),
            (0, false)
        );
        // A second dimension in the same file reports its table as new, which
        // is what invalidates readers holding a stale table list.
        let nether = HighlightQuery {
            dim: "minecraft:the_nether".into(),
            ..q.clone()
        };
        assert_eq!(
            store_rows(&dir, &lock, &nether, &[(1, 1, 5000)], None).unwrap(),
            (1, true)
        );

        let path = db_path(&dir, &q.world, &q.db);
        let db = xaero_db::open_readonly(&path).expect("reads back as a highlight db");
        assert_eq!(db.version, 2);
        assert!(db.tables.iter().any(|t| t == "minecraft:overworld"));
        let v: i64 = db
            .conn
            .query_row(
                "SELECT foundTime FROM \"minecraft:overworld\" WHERE x = 5 AND z = 6",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, 1000);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
