//! Region ingest — the upload half of ADR 007's live-share seam.
//!
//! `POST /ingest/v1/region` accepts a raw region container (the client's
//! `<rx>_<rz>.zip` / `.xaero` bytes) for a (world, dim, mw[, cave], rx, rz),
//! authenticated like position ingest: per-player bearer tokens for remote
//! peers, while loopback clients may skip the token and name themselves via
//! `X-XT-Player` (see `live::local_player`).
//! Every upload is validated by a full decode before anything is written, then
//! stored twice under the server-owned ingest dir:
//!
//! - `players/<player>/world-map/<world>/...` — the uploader's bytes verbatim,
//!   a per-client backup of exactly what their game saved.
//! - `merged/world-map/<world>/...` — tile-merged across every uploader
//!   (the newer observation's tiles win, tiles one side lacks survive), the
//!   shared group map.
//!
//! Both trees are ordinary Xaero layouts and are served as auto-managed roots,
//! so the viewer, merge tools, stats and doctor all work on them unchanged.
//! This is the only code in the server that writes region data, and it only
//! ever writes inside the ingest dir — scanned user roots stay read-only.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use xaero_core::naming::{is_multiworld_folder, CAVE_LAYER_FULL};
use xaero_core::DecodedRegion;

use crate::live::{bucket_allow, Bucket};
use crate::{lock_ok, now_ms, AppState, WorldEntry};

/// Body cap for one region upload. Real 2b2t regions run a few hundred KB to a
/// few MB; anything near this is not a region file.
pub(crate) const REGION_BODY_MAX: usize = 32 << 20;
/// Upload rate per player: full-sync clients throttle themselves, but a burst
/// of freshly-mapped regions must not have to wait a second each.
const RATE_PER_SEC: f64 = 10.0;
const RATE_BURST: f64 = 20.0;
/// |rx|/|rz| cap — the world border (|x| <= 40M blocks) is region 78,125.
const COORD_CAP: i32 = 100_000;
/// Upload-driven rescans are held back until this long after the previous one,
/// so a burst of first-of-a-kind uploads (a full `.xt sync` of a many-world
/// instance) shares one rescan instead of clearing every viewer per world.
const RESCAN_COALESCE: Duration = Duration::from_secs(2);
/// Region stores allowed to run at once. A store decodes up to four regions
/// (the upload, the player's previous copy, the merged file, the self-check),
/// and a crafted upload decodes to hundreds of MB, so this bounds peak memory;
/// four still keeps pace with several friends syncing at their upload rate.
const STORE_CONCURRENCY: usize = 4;
/// Write-lock stripes: uploads of different regions merge in parallel.
const WRITE_STRIPES: usize = 64;
/// Where this run's temp sequence starts: its start time in unix ms. A later
/// run starts higher, so its sweep can tell a crashed run's names from its own
/// even when both had the same pid (always 1 in a container).
static TMP_BASE: LazyLock<u64> = LazyLock::new(now_ms);
/// Makes temp names unique per call, on top of the pid.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The answer to an upload whose world folder name fails `safe_segment`. A
/// friend's client names that folder after their own server-list entry, so
/// the fix is the host's to make.
pub(crate) const BAD_WORLD_NAME: &str = "bad world folder name — the server host can store it \
     under an accepted name with `xaerotools serve --ingest-alias FROM=TO`";

pub(crate) struct IngestState {
    /// Rate buckets keyed by *validated* player name.
    rate: Mutex<HashMap<String, Bucket>>,
    /// Highlight-row uploads get their own budget: a client streaming chunk
    /// finds must not spend the allowance a region upload needs.
    pub(crate) hl_rate: Mutex<HashMap<String, Bucket>>,
    /// Serialize read-modify-write cycles per region: two uploads of the same
    /// coordinate must not interleave decode/merge/rename, in the merged tree
    /// or in a backup. Picked by `write_lock`.
    write_locks: [Mutex<()>; WRITE_STRIPES],
    /// Serializes highlight upserts into the server's databases.
    pub(crate) hl_lock: Mutex<()>,
    /// Caps concurrent region stores (see `STORE_CONCURRENCY`).
    store_gate: Arc<tokio::sync::Semaphore>,
    /// `serve --ingest-alias`: a client's world folder name -> the folder its
    /// uploads are stored under.
    aliases: HashMap<String, String>,
    /// Serializes "new layer appeared" rescans so an upload burst triggers one
    /// rescan, not one per request — and, with them, the folder check and
    /// `/api/roots`, which rescan too.
    pub(crate) rescan_gate: tokio::sync::Mutex<()>,
    /// When an upload last forced a rescan (see `RESCAN_COALESCE`).
    last_rescan: Mutex<Option<Instant>>,
}

impl IngestState {
    pub(crate) fn new(aliases: HashMap<String, String>) -> IngestState {
        IngestState {
            rate: Mutex::new(HashMap::new()),
            hl_rate: Mutex::new(HashMap::new()),
            write_locks: std::array::from_fn(|_| Mutex::new(())),
            hl_lock: Mutex::new(()),
            store_gate: Arc::new(tokio::sync::Semaphore::new(STORE_CONCURRENCY)),
            aliases,
            rescan_gate: tokio::sync::Mutex::new(()),
            last_rescan: Mutex::new(None),
        }
    }

    /// Replaces a client's world folder name with its `--ingest-alias`
    /// target. Runs before validation, so a name the filesystem rule refuses
    /// can still be stored under an accepted one.
    pub(crate) fn alias_world(&self, world: &mut String) {
        if let Some(to) = self.aliases.get(world.as_str()) {
            *world = to.clone();
        }
    }

    /// The write lock of one region of one layer. Keyed without the player,
    /// so every player's backup and the merged file of a coordinate share it;
    /// the layer path is lowercased because a case-insensitive filesystem
    /// stores two spellings of a world in one folder.
    fn write_lock(&self, q: &RegionQuery) -> &Mutex<()> {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        layer_rel(q).to_string_lossy().to_lowercase().hash(&mut h);
        (q.rx, q.rz).hash(&mut h);
        &self.write_locks[(h.finish() % WRITE_STRIPES as u64) as usize]
    }
}

/// Rescans the roots for an upload that named a layer or database the world
/// list does not carry yet. Serialized behind the gate, re-checked under it,
/// and held back until `RESCAN_COALESCE` has passed since the previous
/// upload-driven rescan, so a burst of such uploads shares one rescan: the
/// requests queued behind it find `still_needed` false and skip. Returns
/// whether a rescan ran.
pub(crate) async fn rescan_for_upload(st: &Arc<AppState>, still_needed: impl Fn() -> bool) -> bool {
    let _gate = st.ingest.rescan_gate.lock().await;
    // A rescan that ran while this request queued may already cover it; only
    // a request that still needs one sits out the coalesce window.
    if !still_needed() {
        return false;
    }
    let last = *lock_ok(&st.ingest.last_rescan);
    if let Some(wait) = last.and_then(|t| RESCAN_COALESCE.checked_sub(t.elapsed())) {
        tokio::time::sleep(wait).await;
    }
    if !still_needed() {
        return false;
    }
    crate::rescan_roots(st).await;
    *lock_ok(&st.ingest.last_rescan) = Some(Instant::now());
    true
}

/// The ingest-managed directories that should be served as map roots: one per
/// player that has uploaded, plus the shared merged tree.
pub(crate) fn ingest_roots(ingest_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(ingest_dir.join("players")) {
        for e in entries.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                out.push(e.path());
            }
        }
    }
    let merged = ingest_dir.join("merged");
    if merged.is_dir() {
        out.push(merged);
    }
    out.sort();
    out
}

/// Removes the temp files of uploads that a crash or kill cut short between
/// write and rename. Their names carry a pid and sequence number no later run
/// reuses, so nothing else would ever remove them. A name with this process's
/// pid and a sequence number of this run belongs to an upload in flight and
/// is left alone.
pub(crate) fn sweep_stale_temps(ingest_dir: &Path) {
    let (own, base) = (std::process::id(), *TMP_BASE);
    let mut removed = 0usize;
    let mut stack = vec![ingest_dir.join("players"), ingest_dir.join("merged")];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                eprintln!("ingest: temp sweep cannot read {}: {e}", dir.display());
                continue;
            }
        };
        for e in entries.flatten() {
            let Ok(kind) = e.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(e.path());
            } else if kind.is_file()
                && upload_temp(&e.file_name().to_string_lossy())
                    .is_some_and(|(pid, seq)| pid != own || seq < base)
            {
                match std::fs::remove_file(e.path()) {
                    Ok(()) => removed += 1,
                    Err(err) => eprintln!("ingest: cannot remove {}: {err}", e.path().display()),
                }
            }
        }
    }
    if removed > 0 {
        eprintln!("region ingest: removed {removed} temp file(s) left by interrupted uploads");
    }
}

/// The pid and sequence number in a `write_atomic` temp name,
/// `<name>.tmp-xt-<pid>-<seq>`.
fn upload_temp(name: &str) -> Option<(u32, u64)> {
    let (_, tail) = name.rsplit_once(".tmp-xt-")?;
    let (pid, seq) = tail.split_once('-')?;
    if !pid.bytes().chain(seq.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((pid.parse().ok()?, seq.parse().ok()?))
}

#[derive(serde::Deserialize)]
pub(crate) struct RegionQuery {
    world: String,
    dim: String,
    mw: String,
    rx: i32,
    rz: i32,
    #[serde(default)]
    cave: Option<i32>,
}

/// One path segment as a client may name it (world folders can carry spaces,
/// `$`/`%` escapes, dots). No separators, no traversal, no hidden files.
/// Also the mint-time rule for player names (`/api/tokens`) and for
/// `--ingest-alias` targets.
pub fn safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || " _-.$%()',+&@~".contains(c))
}

fn validate(q: &RegionQuery) -> Result<(), &'static str> {
    if !safe_segment(&q.world) {
        return Err(BAD_WORLD_NAME);
    }
    if !safe_segment(&q.dim)
        || xaero_core::naming::Dimension::from_worldmap_folder(&q.dim).is_none()
    {
        return Err("bad dim folder name");
    }
    if !safe_segment(&q.mw) || !is_multiworld_folder(&q.mw) {
        return Err("bad multiworld folder name");
    }
    // unsigned_abs, because i32::MIN.abs() overflows.
    if q.rx.unsigned_abs() > COORD_CAP as u32 || q.rz.unsigned_abs() > COORD_CAP as u32 {
        return Err("region coordinates out of range");
    }
    // A cave layer is the layer's top block Y >> 4 (a dimension spans at most
    // Y -2032..2031), or Xaero's full-column sentinel.
    if matches!(q.cave, Some(n) if n != CAVE_LAYER_FULL && !(-128..=127).contains(&n)) {
        return Err("cave layer out of range");
    }
    Ok(())
}

/// `world-map/<world>/<dim>/<mw>[/caves/<n>]` — the layer dir below a root.
fn layer_rel(q: &RegionQuery) -> PathBuf {
    let base = Path::new("world-map")
        .join(&q.world)
        .join(&q.dim)
        .join(&q.mw);
    match q.cave {
        None => base,
        Some(n) => base.join("caves").join(n.to_string()),
    }
}

/// Writes `name` through a temp file that is fsynced, stamped and renamed into
/// place. The temp name is unique per process and call, so two uploads of one
/// coordinate can never rename each other's half-written bytes; the fsync
/// means a crash leaves either the old file or the complete new one. The mtime
/// goes on the temp file and travels with the rename, so a failed stamp leaves
/// no wrongly-dated region behind.
fn write_atomic(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    mtime_ms: Option<u64>,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let tmp = dir.join(format!(
        "{name}.tmp-xt-{}-{}",
        std::process::id(),
        *TMP_BASE + TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let dst = dir.join(name);
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if let Some(ms) = mtime_ms {
            filetime::set_file_mtime(&tmp, file_time(ms))?;
        }
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", tmp.display()));
    }
    std::fs::rename(&tmp, &dst).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {}: {e}", dst.display())
    })?;
    Ok(dst)
}

fn file_time(ms: u64) -> filetime::FileTime {
    filetime::FileTime::from_unix_time((ms / 1000) as i64, ((ms % 1000) * 1_000_000) as u32)
}

/// Writes region bytes as `<rx>_<rz>.<ext>` (ext from the container magic) and
/// drops any stale opposite-extension file so one coordinate is one file.
fn write_region_file(
    dir: &Path,
    rx: i32,
    rz: i32,
    bytes: &[u8],
    mtime_ms: Option<u64>,
) -> Result<(), String> {
    let is_zip = bytes.starts_with(b"PK");
    let (ext, other) = if is_zip {
        ("zip", "xaero")
    } else {
        ("xaero", "zip")
    };
    write_atomic(dir, &format!("{rx}_{rz}.{ext}"), bytes, mtime_ms)?;
    let _ = std::fs::remove_file(dir.join(format!("{rx}_{rz}.{other}")));
    Ok(())
}

/// The observation time an upload claims for its region (`X-XT-Mtime`, unix
/// ms — the client's file mtime), clamped to now so a client clock in the
/// future cannot make its tiles beat every later upload; absent or unparsable
/// means now.
fn upload_mtime(headers: &HeaderMap) -> u64 {
    let now = now_ms();
    headers
        .get("x-xt-mtime")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(now, |ms| ms.min(now))
}

/// The answer that makes a client retry an upload later.
const TRUNCATED: &str = "region is truncated — retry after the file settles";

/// The region file of one coordinate in `dir`, either extension, with its
/// bytes; None when there is none.
fn read_region_file(dir: &Path, rx: i32, rz: i32) -> Result<Option<(PathBuf, Vec<u8>)>, String> {
    for ext in ["zip", "xaero"] {
        let path = dir.join(format!("{rx}_{rz}.{ext}"));
        match std::fs::read(&path) {
            Ok(bytes) => return Ok(Some((path, bytes))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        }
    }
    Ok(None)
}

/// The tiles of `incoming` that differ from this player's previous upload of
/// the region (`previous`, its backup as it was before this upload). None
/// when there is no usable previous upload: then the whole file stands for
/// one observation.
fn changed_since(
    previous: Option<&(PathBuf, Vec<u8>)>,
    bytes: &[u8],
    incoming: &DecodedRegion,
) -> Option<DecodedRegion> {
    let previous = previous?;
    if previous.1.as_slice() == bytes {
        return Some(DecodedRegion {
            version: incoming.version,
            region: Default::default(),
            palettes: Default::default(),
            truncated: false,
            trailing: 0,
        });
    }
    decode_previous(previous).map(|dec| xaero_core::merge::changed_tiles(&dec, incoming))
}

/// This player's previous upload of the region, decoded; None when it does
/// not decode whole.
fn decode_previous((path, prev): &(PathBuf, Vec<u8>)) -> Option<DecodedRegion> {
    match xaero_core::read_region_container(prev).and_then(|s| xaero_core::decode_region(&s)) {
        Ok(dec) if !dec.truncated => Some(dec),
        Ok(_) => {
            eprintln!(
                "ingest: previous backup {} is truncated — merging by whole-file time",
                path.display()
            );
            None
        }
        Err(e) => {
            eprintln!(
                "ingest: previous backup {} does not decode ({e}) — merging by whole-file time",
                path.display()
            );
            None
        }
    }
}

/// The tiles of `incoming` changed since this player's `previous` upload whose
/// slot in `merged` still holds exactly that previous tile. As far as the
/// server can tell nobody has replaced the player's own observation there, so
/// the change is taken as the newest one of that slot even when the file as a
/// whole is older than `merged`. A tile is content without a time, so one
/// case is beyond telling: someone else re-observed that very same tile after
/// a change and back (a crop, a trapdoor), and the older change then wins.
fn own_changes(
    previous: &DecodedRegion,
    merged: &DecodedRegion,
    incoming: &DecodedRegion,
) -> DecodedRegion {
    let fresh = xaero_core::merge::changed_tiles(previous, incoming);
    let replaced = xaero_core::merge::changed_tiles(previous, merged);
    let chunks = fresh
        .region
        .chunks
        .into_iter()
        .filter_map(|(key, chunk)| {
            let other = replaced.region.chunk(key >> 4, key & 0xF);
            let tiles: Vec<Option<xaero_core::Tile>> = chunk
                .tiles
                .into_iter()
                .enumerate()
                .map(|(t, tile)| tile.filter(|_| other.is_none_or(|r| r.tiles[t].is_none())))
                .collect();
            tiles
                .iter()
                .any(Option::is_some)
                .then_some((key, xaero_core::TileChunk { tiles }))
        })
        .collect();
    DecodedRegion {
        region: xaero_core::Region { chunks },
        ..fresh
    }
}

/// Which of an upload's two files it actually changed, so only those are
/// announced to viewers.
#[derive(Debug)]
pub(crate) struct Stored {
    pub(crate) backup: bool,
    pub(crate) merged: bool,
    /// The region's chunks the upload holds a tile of: the live-preview
    /// chunks it replaces.
    pub(crate) held: crate::preview::ChunkMask,
}

/// The whole blocking side of one upload: decode-validate, merge into the
/// shared tree, back up verbatim. `mtime_ms` is when the client's game wrote
/// the file — it becomes the backup's mtime and decides which side's tiles
/// win in the merged tree. Factored off the handler so tests can drive it
/// without HTTP.
pub(crate) fn store_upload(
    ingest_dir: &Path,
    write_lock: &Mutex<()>,
    player: &str,
    q: &RegionQuery,
    bytes: &[u8],
    mtime_ms: u64,
) -> Result<Stored, (StatusCode, String)> {
    let bad = |m: &str| (StatusCode::BAD_REQUEST, m.to_string());
    let internal = |m: String| (StatusCode::INTERNAL_SERVER_ERROR, m);
    let stream = match xaero_core::read_region_container(bytes) {
        Ok(stream) => stream,
        // A zip cut short has no central directory yet.
        Err(xaero_core::CodecError::Zip(_)) if bytes.starts_with(b"PK") => {
            return Err(bad(TRUNCATED))
        }
        Err(e) => return Err(bad(&format!("unreadable region container: {e}"))),
    };
    let incoming = xaero_core::decode_region(&stream)
        .map_err(|e| bad(&format!("region does not decode: {e}")))?;
    if incoming.truncated {
        if incoming.region.chunks.is_empty() {
            // Not one whole chunk: no game wrote this, and a retry cannot help.
            return Err(bad("region does not decode: no complete chunk record"));
        }
        // The client has the complete file; a short read means it caught the
        // game mid-write. Rejecting makes it retry after the file settles.
        return Err(bad(TRUNCATED));
    }

    let rel = layer_rel(q);
    // Every upload of this coordinate, from any player, holds this lock, so
    // they never interleave in a backup or in the merged read-modify-write.
    // A poisoned lock is taken back rather than turning every later upload
    // into a 500.
    let _guard = lock_ok(write_lock);
    let backup_dir = ingest_dir.join("players").join(player).join(&rel);
    let merged_dir = ingest_dir.join("merged").join(&rel);
    let previous = read_region_file(&backup_dir, q.rx, q.rz).unwrap_or_else(|e| {
        eprintln!("ingest: {e} — merging by whole-file time");
        None
    });
    let existing = read_region_file(&merged_dir, q.rx, q.rz).map_err(|e| {
        // Only a missing file may be replaced outright: anything else would
        // swap the group's map for this one upload.
        eprintln!("ingest: {e}");
        internal(e)
    })?;
    let merged_from_existing = existing.and_then(|(path, old)| {
        // An undecodable merged file (torn write from a crash) must not wedge
        // the coordinate forever: fall through to a fresh verbatim copy.
        let dec = xaero_core::read_region_container(&old)
            .and_then(|s| xaero_core::decode_region(&s).map(|dec| (s, dec)));
        match dec {
            Ok((old_stream, dec)) => Some((path, old_stream, dec)),
            Err(e) => {
                eprintln!(
                    "ingest: replacing unreadable merged {}: {e}",
                    path.display()
                );
                None
            }
        }
    });
    let merged = match merged_from_existing {
        None => {
            write_region_file(&merged_dir, q.rx, q.rz, bytes, Some(mtime_ms)).map_err(internal)?;
            true
        }
        Some((path, old_stream, old)) => {
            let existing_mtime = crate::config::mtime_ms(&path);
            // Tiles from the newer observation win, whichever side that is: a
            // client syncing a months-old map must not overwrite what a fresher
            // upload already put here, and tiles only one side has survive.
            // A file carries one mtime for all its tiles, and the game
            // re-stamps a file it merely passes, so when this player's last
            // upload is at hand only the tiles that changed since then carry
            // the upload's time; the rest rank below what is already here.
            // `claimed` is the newest observation the upload brings.
            let (merged, claimed) = if mtime_ms < existing_mtime {
                // Older than the file, so it only fills holes — except where
                // the file still holds this player's own last tile and the
                // player has changed it since. Otherwise a change whose upload
                // lands after someone else's newer stamp (a slower link, a
                // clock behind) is lost, and once the backup moves on it no
                // longer even counts as a change. Only for an upload newer
                // than the backup: an old copy re-sent must not undo it.
                let own = previous
                    .as_ref()
                    .filter(|(path, prev)| {
                        prev.as_slice() != bytes && crate::config::mtime_ms(path) < mtime_ms
                    })
                    .and_then(decode_previous)
                    .map(|prev| own_changes(&prev, &old, &incoming));
                let merged = match own {
                    Some(own) if !own.region.chunks.is_empty() => xaero_core::merge::merge_regions(
                        &xaero_core::merge::merge_regions(&own, &old),
                        &incoming,
                    ),
                    _ => xaero_core::merge::merge_regions(&old, &incoming),
                };
                (merged, mtime_ms)
            } else {
                match changed_since(previous.as_ref(), bytes, &incoming) {
                    None => (xaero_core::merge::merge_regions(&incoming, &old), mtime_ms),
                    Some(fresh) if fresh.region.chunks.is_empty() => (
                        xaero_core::merge::merge_regions(&old, &incoming),
                        existing_mtime,
                    ),
                    Some(fresh) => (
                        xaero_core::merge::merge_regions(
                            &xaero_core::merge::merge_regions(&fresh, &old),
                            &incoming,
                        ),
                        mtime_ms,
                    ),
                }
            };
            let stream = xaero_core::encode_region(&merged);
            // The mtime is the merged file's identity to every cache (tiles,
            // ETags, thumbnails, pyramid.db) and its weight in the folder
            // merger, which must never see it newer than what it holds. So
            // unchanged content keeps the file as it is unless a newer
            // observation confirmed it, and changed content always moves the
            // time — 1 ms past the old one when the upload brings nothing
            // newer, a step a filesystem with coarser mtimes (FAT, ext3,
            // HFS+) loses.
            if stream == old_stream {
                if claimed > existing_mtime {
                    filetime::set_file_mtime(&path, file_time(claimed))
                        .map_err(|e| internal(format!("set mtime {}: {e}", path.display())))?;
                    true
                } else {
                    false
                }
            } else {
                xaero_core::check_encoded(&merged, &stream)
                    .map_err(|e| internal(format!("merge self-check: {e}")))?;
                let container = xaero_core::write_region_container(&stream)
                    .map_err(|e| internal(format!("zip: {e}")))?;
                write_region_file(
                    &merged_dir,
                    q.rx,
                    q.rz,
                    &container,
                    Some(claimed.max(existing_mtime + 1)),
                )
                .map_err(internal)?;
                true
            }
        }
    };
    // The backup goes last: the next upload's changes are measured against
    // it, so it must not run ahead of a merge that failed. Nor may an old copy
    // of the map take its place (a second instance's, or an old folder synced
    // under an alias): measured against that, the player's next save would
    // count as changed in every tile, and win over everyone.
    let backup = match &previous {
        Some((path, prev))
            if crate::config::mtime_ms(path) > mtime_ms
                || prev.as_slice() == bytes && crate::config::mtime_ms(path) == mtime_ms =>
        {
            false
        }
        _ => {
            write_region_file(&backup_dir, q.rx, q.rz, bytes, Some(mtime_ms)).map_err(internal)?;
            true
        }
    };
    Ok(Stored {
        backup,
        merged,
        held: crate::preview::chunk_mask(&incoming.region),
    })
}

/// The preview canvas whose chunks an upload of this layer replaces: the
/// surface, and the Nether's full-column layer, which is what the
/// roof-removed nether preview depicts. None for a numbered cave layer — not
/// the terrain the canvas shows.
fn preview_canvas(q: &RegionQuery) -> Option<String> {
    let dim = xaero_core::naming::Dimension::from_worldmap_folder(&q.dim)?;
    let replaces = match q.cave {
        None => true,
        Some(n) => n == CAVE_LAYER_FULL && dim == xaero_core::naming::Dimension::Nether,
    };
    replaces.then(|| dim.resource_key())
}

/// Whether two world names are one folder on the disk of this system. Where
/// they are, a friend's other spelling of a world must count as known, or
/// every upload of it triggers a rescan that finds nothing new.
pub(crate) fn same_world_folder(a: &str, b: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

/// True when both ingest roots already carry this (world, dim, mw, cave) — the
/// watcher covers the layer dirs, so no rescan is needed for this upload.
fn layer_known(worlds: &[WorldEntry], st: &AppState, player: &str, q: &RegionQuery) -> bool {
    let roots = [
        st.ingest_dir.join("players").join(player),
        st.ingest_dir.join("merged"),
    ];
    roots.iter().all(|root| {
        let root = crate::canon(root);
        worlds.iter().any(|we| {
            we.root == root
                && same_world_folder(&we.world.id, &q.world)
                && we.world.dims.iter().any(|d| {
                    d.folder == q.dim
                        && d.multiworlds.iter().any(|m| {
                            m.id == q.mw
                                && match q.cave {
                                    None => true,
                                    Some(n) => m.cave_layers.contains(&n),
                                }
                        })
                })
        })
    })
}

// ------------------------------------------------- POST /ingest/v1/region --

pub(crate) async fn ingest_region(
    State(st): State<Arc<AppState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(mut q): Query<RegionQuery>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    // Everything that can reject runs before the body is read: a peer with no
    // token, a bad name or an exhausted bucket never gets to park 32 MiB in
    // memory first.
    // Tokenless loopback clients name themselves here; ignored when a valid
    // token names the player (the token is the stronger claim).
    let declared = headers.get("x-xt-player").and_then(|v| v.to_str().ok());
    let player = match crate::live::ingest_player(&st, &headers, peer, declared).await {
        Ok(a) => a.player,
        Err(resp) => return resp,
    };
    if !safe_segment(&player) {
        // Player names become directory names; a token generated for an unsafe
        // one is a server-side misconfiguration, not a client error.
        return (
            StatusCode::FORBIDDEN,
            "player name is not filesystem-safe — regenerate the token for a simpler name",
        )
            .into_response();
    }
    st.ingest.alias_world(&mut q.world);
    if let Err(msg) = validate(&q) {
        return (StatusCode::BAD_REQUEST, msg).into_response();
    }
    if q.cave.is_some() && st.ingest_no_caves {
        return (
            StatusCode::FORBIDDEN,
            "cave-layer uploads are disabled on this server (--ingest-no-caves)",
        )
            .into_response();
    }
    {
        let mut rate = lock_ok(&st.ingest.rate);
        let bucket = rate
            .entry(player.clone())
            .or_insert_with(|| Bucket::new(RATE_BURST, now_ms()));
        if !bucket_allow(bucket, now_ms(), RATE_PER_SEC, RATE_BURST) {
            return (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
        }
    }
    let body = match axum::body::to_bytes(req.into_body(), REGION_BODY_MAX).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "region too large").into_response(),
    };
    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "empty body").into_response();
    }
    let mtime_ms = upload_mtime(&headers);
    let read_ms = now_ms();

    let known_before = layer_known(&st.worlds.read().unwrap().clone(), &st, &player, &q);
    // Taken only now that the body is in, so a slow sender never holds a
    // slot; owned by the store task, so a client that hangs up cannot free
    // its slot while the decode it started is still running.
    let Ok(permit) = st.ingest.store_gate.clone().acquire_owned().await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "upload gate closed").into_response();
    };
    let st2 = st.clone();
    let player2 = player.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let out = store_upload(
            &st2.ingest_dir,
            st2.ingest.write_lock(&q),
            &player2,
            &q,
            &body,
            mtime_ms,
        );
        drop(permit);
        (out, q)
    })
    .await;
    let (stored, q) = match stored {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ingest: store task failed: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "store task failed").into_response();
        }
    };
    let stored = match stored {
        Ok(stored) => stored,
        Err((code, msg)) => return (code, msg).into_response(),
    };

    // Nudge the invalidation pipeline directly instead of waiting for inotify
    // to notice our own writes — the upload is visible in the viewer within
    // one debounce interval even on filesystems with unreliable watches. The
    // debouncer re-stats, so the synthesized extension does not matter. A
    // file the upload left as it was is not announced.
    let rel = layer_rel(&q);
    let file = format!("{}_{}.zip", q.rx, q.rz);
    for (changed, root) in [
        (stored.backup, st.ingest_dir.join("players").join(&player)),
        (stored.merged, st.ingest_dir.join("merged")),
    ] {
        if changed {
            let _ = st
                .live
                .fs_tx
                .send(crate::live::FsEvent::Path(root.join(&rel).join(&file)));
        }
    }
    // The authoritative region replaces the live-preview chunks it holds —
    // but only after the fresh tiles have had time to reach viewers (debounce
    // plus a refresh round-trip). The preview layer draws on top, so clearing
    // it immediately flashed the *old* map for a second before the new
    // imagery landed underneath; cleared late, the swap is invisible because
    // near-identical imagery is already there. Until then the canvas briefly
    // keeps chunks the upload also holds, which depict the same terrain.
    if let Some(dim_key) = preview_canvas(&q) {
        let st3 = st.clone();
        let (rx, rz, held) = (q.rx, q.rz, stored.held);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
            if st3.preview.evict_region(&dim_key, rx, rz, &held, read_ms) {
                crate::preview::announce(&st3, &dim_key, serde_json::json!([[rx, rz]]));
            }
        });
    }

    if !known_before {
        // First region of a new world/dim/mw (or a brand-new player root): the
        // world list has to grow and the watcher to cover it. Coalesced so a burst
        // of such uploads costs one rescan. The answer does not wait for it:
        // the upload is already stored, and the rescan may sit out the
        // coalesce window.
        tokio::spawn(async move {
            rescan_for_upload(&st, || {
                !layer_known(&st.worlds.read().unwrap().clone(), &st, &player, &q)
            })
            .await;
        });
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(world: &str, dim: &str, mw: &str) -> RegionQuery {
        RegionQuery {
            world: world.into(),
            dim: dim.into(),
            mw: mw.into(),
            rx: 1,
            rz: -2,
            cave: None,
        }
    }

    #[test]
    fn validates_path_segments() {
        assert!(validate(&q("Multiplayer_2b2t", "null", "mw$default")).is_ok());
        assert!(validate(&q("Multiplayer_2b2t.org", "DIM-1", "mw$-542221765")).is_ok());
        assert!(validate(&q(
            "Multiplayer_Minecraft Server",
            "minecraft$worlds%2b2t%2b2t_1",
            "cm$converted"
        ))
        .is_ok());
        // Traversal, separators, hidden files, foreign folders.
        assert!(validate(&q("../evil", "null", "mw$default")).is_err());
        assert!(validate(&q("a/b", "null", "mw$default")).is_err());
        assert!(validate(&q("w", "not-a-dim", "mw$default")).is_err());
        assert!(validate(&q("w", "null", "region-files")).is_err());
        assert!(validate(&q(".hidden", "null", "mw$default")).is_err());
        assert!(validate(&q("", "null", "mw$default")).is_err());
        let mut far = q("w", "null", "mw$default");
        far.rx = COORD_CAP + 1;
        assert!(validate(&far).is_err());
        far.rx = i32::MIN;
        assert!(validate(&far).is_err());
        far.rx = 0;
        far.rz = i32::MIN;
        assert!(validate(&far).is_err());
        // Cave layers: Y >> 4 of any buildable height, or the full-column id.
        let mut cave = q("w", "null", "mw$default");
        for n in [CAVE_LAYER_FULL, -128, 0, 127] {
            cave.cave = Some(n);
            assert!(validate(&cave).is_ok(), "cave {n}");
        }
        for n in [-129, 128, 999_999, i32::MAX] {
            cave.cave = Some(n);
            assert!(validate(&cave).is_err(), "cave {n}");
        }
    }

    #[test]
    fn aliases_rename_the_world_and_a_coordinate_is_one_lock() {
        let st = IngestState::new(HashMap::from([(
            "Multiplayer_2b2t [main]".to_string(),
            "Multiplayer_2b2t".to_string(),
        )]));
        let mut world = "Multiplayer_2b2t [main]".to_string();
        st.alias_world(&mut world);
        assert_eq!(world, "Multiplayer_2b2t");
        let mut other = "Multiplayer_2b2t.org".to_string();
        st.alias_world(&mut other);
        assert_eq!(other, "Multiplayer_2b2t.org");
        // Two spellings a case-insensitive filesystem stores in one folder.
        assert!(std::ptr::eq(
            st.write_lock(&q("World", "null", "mw$default")),
            st.write_lock(&q("WORLD", "null", "mw$default"))
        ));
    }

    #[test]
    fn layer_rel_shapes() {
        let mut r = q("W", "null", "mw$default");
        assert_eq!(layer_rel(&r), Path::new("world-map/W/null/mw$default"));
        r.cave = Some(7);
        assert_eq!(
            layer_rel(&r),
            Path::new("world-map/W/null/mw$default/caves/7")
        );
    }

    /// Two observation times a day apart, well in the past so the clamp to
    /// now never bites.
    const T1: u64 = 1_700_000_000_000;
    const T2: u64 = T1 + 86_400_000;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xt-ingest-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A region container holding flat grass tiles in chunk (0,0), one per
    /// `(slot, height)`.
    fn region(tiles: &[(usize, i16)]) -> Vec<u8> {
        let mut slots: Vec<Option<xaero_core::Tile>> = (0..16).map(|_| None).collect();
        for &(slot, height) in tiles {
            slots[slot] = Some(xaero_core::Tile {
                pixels: (0..256)
                    .map(|_| xaero_core::Pixel {
                        params: 0,
                        state: None,
                        height,
                        legacy_height: None,
                        top_height: None,
                        overlays: Default::default(),
                        biome: None,
                    })
                    .collect(),
                interp_version: 1,
                cave_start: 0,
                cave_depth: 32,
            });
        }
        let dr = DecodedRegion {
            version: xaero_core::FormatVersion { major: 7, minor: 8 },
            region: xaero_core::Region {
                chunks: vec![(0, xaero_core::TileChunk { tiles: slots })],
            },
            palettes: Default::default(),
            truncated: false,
            trailing: 0,
        };
        xaero_core::write_region_container(&xaero_core::encode_region(&dr)).unwrap()
    }

    /// `(slot, height)` of every tile in chunk (0,0) of a region file.
    fn tiles_of(path: &Path) -> Vec<(usize, i16)> {
        let dec = xaero_core::read_region_container(&std::fs::read(path).unwrap())
            .and_then(|s| xaero_core::decode_region(&s))
            .unwrap();
        let chunk = dec.region.chunk(0, 0).unwrap();
        (0..16)
            .filter_map(|t| {
                chunk.tiles[t]
                    .as_ref()
                    .map(|tile| (t, tile.pixels[0].height))
            })
            .collect()
    }

    const LAYER: &str = "world-map/W/null/mw$default";

    #[test]
    fn only_tiles_changed_since_a_players_last_upload_carry_its_time() {
        let dir = scratch("delta");
        let lock = Mutex::new(());
        let req = q("W", "null", "mw$default");
        let merged = dir.join(format!("merged/{LAYER}/1_-2.zip"));
        store_upload(&dir, &lock, "Alice", &req, &region(&[(0, 10), (1, 10)]), T1).unwrap();
        // Bob maps tile 0 later: a base built since Alice was there.
        store_upload(&dir, &lock, "Bob", &req, &region(&[(0, 50)]), T2).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 10)]);

        // Alice's game saves the region again today. Tile 1 is re-mapped,
        // tile 0 is what she already sent: her file's new mtime must not
        // revert Bob's base to her old view.
        let t3 = T2 + 1_000;
        let again = region(&[(0, 10), (1, 20)]);
        store_upload(&dir, &lock, "Alice", &req, &again, t3).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 20)]);
        assert_eq!(crate::config::mtime_ms(&merged), t3);

        // Re-stamped without a change, it claims nothing at all.
        let stored = store_upload(&dir, &lock, "Alice", &req, &again, t3 + 1_000).unwrap();
        assert!(stored.backup && !stored.merged);
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 20)]);
        assert_eq!(crate::config::mtime_ms(&merged), t3);

        // Carol has no earlier upload of the region to compare with, so her
        // whole file is one observation, and it is the newest.
        store_upload(&dir, &lock, "Carol", &req, &region(&[(0, 70)]), t3 + 2_000).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 70), (1, 20)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Alice's change reaches the server after Bob's newer upload of the same
    /// region. Where the merged file still holds her own last tile, her change
    /// is the newest view of it, late or not; where Bob's tile is, his stays.
    #[test]
    fn a_late_upload_still_updates_the_players_own_tiles() {
        let dir = scratch("late");
        let lock = Mutex::new(());
        let req = q("W", "null", "mw$default");
        let merged = dir.join(format!("merged/{LAYER}/1_-2.zip"));
        store_upload(&dir, &lock, "Alice", &req, &region(&[(0, 10), (1, 10)]), T1).unwrap();
        store_upload(&dir, &lock, "Bob", &req, &region(&[(0, 50), (5, 50)]), T2).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 10), (5, 50)]);

        let late = T2 - 500;
        store_upload(
            &dir,
            &lock,
            "Alice",
            &req,
            &region(&[(0, 20), (1, 20)]),
            late,
        )
        .unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 20), (5, 50)]);

        // Her next save, newer than everything, is measured against that
        // backup: tile 1 is unchanged and simply stays hers.
        let next = region(&[(0, 20), (1, 20), (2, 30)]);
        store_upload(&dir, &lock, "Alice", &req, &next, T2 + 60_000).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 20), (2, 30), (5, 50)]);

        // An old copy of her map re-sent later must not undo her newer tile.
        store_upload(&dir, &lock, "Alice", &req, &region(&[(1, 10)]), T1).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 20), (2, 30), (5, 50)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Syncing an old copy of the map must not become what the player's next
    /// save is compared with: all of it would look new and win.
    #[test]
    fn an_old_copy_does_not_replace_the_players_newer_backup() {
        let dir = scratch("old-copy");
        let lock = Mutex::new(());
        let req = q("W", "null", "mw$default");
        let merged = dir.join(format!("merged/{LAYER}/1_-2.zip"));
        let backup = dir.join(format!("players/Alice/{LAYER}/1_-2.zip"));
        let now = region(&[(0, 10), (1, 10)]);
        store_upload(&dir, &lock, "Alice", &req, &now, T1).unwrap();
        store_upload(&dir, &lock, "Bob", &req, &region(&[(0, 50)]), T2).unwrap();

        let old = region(&[(0, 5), (7, 5)]);
        let stored = store_upload(&dir, &lock, "Alice", &req, &old, T1 - 1_000).unwrap();
        assert!(!stored.backup && stored.merged, "it still fills holes");
        assert_eq!(std::fs::read(&backup).unwrap(), now);

        let next = region(&[(0, 10), (1, 20)]);
        store_upload(&dir, &lock, "Alice", &req, &next, T2 + 60_000).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 50), (1, 20), (7, 5)]);
        assert_eq!(std::fs::read(&backup).unwrap(), next);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merged_time_moves_exactly_when_the_merged_content_does() {
        let dir = scratch("stamp");
        let lock = Mutex::new(());
        let req = q("W", "null", "mw$default");
        let merged = dir.join(format!("merged/{LAYER}/1_-2.zip"));
        let alice = region(&[(0, 10)]);
        let stored = store_upload(&dir, &lock, "Alice", &req, &alice, T2).unwrap();
        assert!(stored.backup && stored.merged);

        // The same upload again writes nothing, so nothing is announced.
        let stored = store_upload(&dir, &lock, "Alice", &req, &alice, T2).unwrap();
        assert!(!stored.backup && !stored.merged);
        assert_eq!(std::fs::read(&merged).unwrap(), alice);
        assert_eq!(crate::config::mtime_ms(&merged), T2);

        // An older copy that fills a hole changes the file, so its time moves
        // one ms past the newer observation it still holds.
        let bob = region(&[(1, 30)]);
        store_upload(&dir, &lock, "Bob", &req, &bob, T1).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 10), (1, 30)]);
        assert_eq!(crate::config::mtime_ms(&merged), T2 + 1);
        let stored = store_upload(&dir, &lock, "Bob", &req, &bob, T1).unwrap();
        assert!(!stored.backup && !stored.merged);
        assert_eq!(crate::config::mtime_ms(&merged), T2 + 1);

        // A newer observation of exactly what is there moves the time and
        // leaves the bytes.
        let before = std::fs::read(&merged).unwrap();
        let stored = store_upload(&dir, &lock, "Carol", &req, &before, T2 + 5_000).unwrap();
        assert!(stored.merged);
        assert_eq!(std::fs::read(&merged).unwrap(), before);
        assert_eq!(crate::config::mtime_ms(&merged), T2 + 5_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_upload_replaces_the_surface_preview_of_the_chunks_its_file_holds() {
        let dir = scratch("held");
        let lock = Mutex::new(());
        let req = q("W", "null", "mw$default");
        // Region-local chunk (0,0) is tile slot 0, chunk (1,1) is slot 5.
        let stored =
            store_upload(&dir, &lock, "Alice", &req, &region(&[(0, 10), (5, 10)]), T1).unwrap();
        let mut held = [0u32; 32];
        held[0] = 1;
        held[1] = 1 << 1;
        assert_eq!(stored.held, held);
        // What the uploaded file holds, not what the merged file now does.
        let stored = store_upload(&dir, &lock, "Bob", &req, &region(&[(1, 30)]), T2).unwrap();
        let mut held = [0u32; 32];
        held[0] = 1 << 1;
        assert_eq!(stored.held, held);
        let _ = std::fs::remove_dir_all(&dir);

        let mut surface = q("W", "null", "mw$default");
        assert_eq!(
            preview_canvas(&surface).as_deref(),
            Some("minecraft:overworld")
        );
        for cave in [3, -4, CAVE_LAYER_FULL] {
            surface.cave = Some(cave);
            assert_eq!(preview_canvas(&surface), None, "overworld cave {cave}");
        }
        let mut nether = q("W", "DIM-1", "mw$default");
        assert_eq!(
            preview_canvas(&nether).as_deref(),
            Some("minecraft:the_nether")
        );
        nether.cave = Some(CAVE_LAYER_FULL);
        assert_eq!(
            preview_canvas(&nether).as_deref(),
            Some("minecraft:the_nether")
        );
        nether.cave = Some(2);
        assert_eq!(preview_canvas(&nether), None);
    }

    #[test]
    fn a_cut_zip_is_retried_and_garbage_is_not() {
        let dir = scratch("cut");
        let lock = Mutex::new(());
        let req = q("W", "null", "mw$default");
        let full = region(&[(0, 10)]);
        let (code, msg) =
            store_upload(&dir, &lock, "Alice", &req, &full[..full.len() / 2], T1).unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(msg.contains("truncated"), "{msg}");
        let (code, msg) =
            store_upload(&dir, &lock, "Alice", &req, b"not a region", T1).unwrap_err();
        assert_eq!(code, StatusCode::BAD_REQUEST);
        assert!(!msg.contains("truncated"), "{msg}");
        assert!(!dir.exists(), "a rejected upload writes nothing");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_merged_file_fails_the_upload_instead_of_being_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("unreadable");
        let lock = Mutex::new(());
        let req = q("W", "null", "mw$default");
        let merged = dir.join(format!("merged/{LAYER}/1_-2.zip"));
        let backup = dir.join(format!("players/Alice/{LAYER}/1_-2.zip"));
        store_upload(&dir, &lock, "Alice", &req, &region(&[(0, 10)]), T1).unwrap();
        store_upload(&dir, &lock, "Bob", &req, &region(&[(1, 30)]), T2).unwrap();
        let (merged_before, backup_before) = (
            std::fs::read(&merged).unwrap(),
            std::fs::read(&backup).unwrap(),
        );

        let set_mode =
            |mode| std::fs::set_permissions(&merged, std::fs::Permissions::from_mode(mode));
        set_mode(0o000).unwrap();
        if std::fs::read(&merged).is_ok() {
            eprintln!("this user reads mode-000 files (root?); skipping");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let change = region(&[(0, 11)]);
        let failed = store_upload(&dir, &lock, "Alice", &req, &change, T2 + 1_000);
        set_mode(0o644).unwrap();
        assert_eq!(failed.unwrap_err().0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            std::fs::read(&merged).unwrap(),
            merged_before,
            "merged left alone"
        );
        // The backup must not run ahead of the failed merge: the retry is
        // measured against it.
        assert_eq!(std::fs::read(&backup).unwrap(), backup_before);

        store_upload(&dir, &lock, "Alice", &req, &change, T2 + 1_000).unwrap();
        assert_eq!(tiles_of(&merged), vec![(0, 11), (1, 30)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_temp_sweep_removes_only_upload_temps_of_other_runs() {
        assert_eq!(upload_temp("5_5.zip.tmp-xt-285168-0"), Some((285168, 0)));
        assert_eq!(upload_temp("5_5.zip.tmp-xt"), None, "the folder merger's");
        assert_eq!(upload_temp("5_5.zip.tmp-xt-12-x"), None);
        assert_eq!(upload_temp("5_5.zip.tmp-xt-12-"), None);
        assert_eq!(upload_temp("5_5.zip"), None);

        let dir = scratch("sweep");
        let layer = dir.join(format!("players/P/{LAYER}"));
        let outside = dir.join("elsewhere");
        std::fs::create_dir_all(&layer).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let own = std::process::id();
        let stale = [
            layer.join(format!("1_1.zip.tmp-xt-{}-3", own.wrapping_add(1))),
            // An earlier run that had this pid: its numbers end below ours.
            layer.join(format!("1_1.zip.tmp-xt-{own}-{}", *TMP_BASE - 1)),
        ];
        let keep = [
            layer.join(format!("1_1.zip.tmp-xt-{own}-{}", *TMP_BASE + 4)),
            layer.join("1_1.zip"),
            layer.join("2_2.zip.tmp-xt"),
            outside.join(format!("3_3.zip.tmp-xt-{}-1", own.wrapping_add(1))),
        ];
        for f in keep.iter().chain(&stale) {
            std::fs::write(f, b"x").unwrap();
        }
        sweep_stale_temps(&dir);
        for f in &stale {
            assert!(!f.exists(), "{}", f.display());
        }
        for f in &keep {
            assert!(f.exists(), "{}", f.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires corpus (XAERO_CORPUS)"]
    fn stores_backup_and_merges_shared_from_corpus() {
        let root = test_support::corpus_root().expect("XAERO_CORPUS");
        // Two real copies of the same coordinate: major-6 (1.21.4) and
        // major-7 (1.21.8) — a genuine cross-version merge.
        let a = std::fs::read(
            root.join("xaero1.21.4/world-map/Multiplayer_2b2t/DIM-1/mw$default/0_-559.zip"),
        )
        .unwrap();
        let b = std::fs::read(
            root.join("xaero1.21.8/world-map/Multiplayer_2b2t/DIM-1/mw$default/0_-559.zip"),
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("xt-ingest-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lock = Mutex::new(());
        let mut req = q("Multiplayer_2b2t", "DIM-1", "mw$default");
        req.rx = 0;
        req.rz = -559;

        store_upload(&dir, &lock, "Alice", &req, &a, T1).unwrap();
        let backup =
            dir.join("players/Alice/world-map/Multiplayer_2b2t/DIM-1/mw$default/0_-559.zip");
        assert_eq!(std::fs::read(&backup).unwrap(), a, "backup is verbatim");
        let merged = dir.join("merged/world-map/Multiplayer_2b2t/DIM-1/mw$default/0_-559.zip");
        assert_eq!(
            std::fs::read(&merged).unwrap(),
            a,
            "first write is verbatim"
        );

        // A second client uploads its own copy: backup separate, merged re-encoded.
        store_upload(&dir, &lock, "Bob", &req, &b, T2).unwrap();
        let bob = dir.join("players/Bob/world-map/Multiplayer_2b2t/DIM-1/mw$default/0_-559.zip");
        assert_eq!(std::fs::read(&bob).unwrap(), b);
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            a,
            "Alice's backup untouched"
        );
        let out = std::fs::read(&merged).unwrap();
        assert_ne!(out, a);
        let dec = xaero_core::read_region_container(&out)
            .and_then(|s| xaero_core::decode_region(&s))
            .unwrap();
        assert_eq!((dec.version.major, dec.version.minor), (7, 8));
        assert!(!dec.truncated);

        // Garbage is rejected outright and writes nothing new.
        let mut junk = q("Multiplayer_2b2t", "DIM-1", "mw$default");
        junk.rx = 9;
        junk.rz = 9;
        assert!(store_upload(&dir, &lock, "Alice", &junk, b"not a region", T2).is_err());
        assert!(!dir
            .join("players/Alice/world-map/Multiplayer_2b2t/DIM-1/mw$default/9_9.zip")
            .exists());

        assert_eq!(ingest_roots(&dir).len(), 3, "Alice, Bob, merged");
        assert_eq!(
            crate::config::mtime_ms(&backup),
            T1,
            "backup keeps the client's mtime"
        );
        assert_eq!(
            crate::config::mtime_ms(&merged),
            T2,
            "merged carries the newer time"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The newer observation wins whichever order the uploads arrive in: a
    /// months-old sync must not overwrite tiles a fresher upload already put
    /// in the merged tree. The merged file's mtime is the newer of the two,
    /// one ms past it when the older upload changed the file.
    #[test]
    #[ignore = "requires corpus (XAERO_CORPUS)"]
    fn older_upload_does_not_overwrite_newer_merged_tiles() {
        let root = test_support::corpus_root().expect("XAERO_CORPUS");
        // The first same-name pair whose two copies really differ where they
        // overlap — a pair whose merge is the same either way proves nothing.
        let dir_a = root.join("xaero1.21.4/world-map/Multiplayer_2b2t/DIM-1/mw$default");
        let dir_b = root.join("xaero1.21.8/world-map/Multiplayer_2b2t/DIM-1/mw$default");
        let dec = |bytes: &[u8]| {
            xaero_core::read_region_container(bytes)
                .and_then(|s| xaero_core::decode_region(&s))
                .unwrap()
        };
        let mut names: Vec<String> = std::fs::read_dir(&dir_a)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".zip") && dir_b.join(n).is_file())
            .collect();
        names.sort();
        let mut pick = None;
        for name in names {
            let (a, b) = (
                std::fs::read(dir_a.join(&name)).unwrap(),
                std::fs::read(dir_b.join(&name)).unwrap(),
            );
            let (da, db) = (dec(&a), dec(&b));
            let newer_wins = xaero_core::encode_region(&xaero_core::merge::merge_regions(&db, &da));
            let older_wins = xaero_core::encode_region(&xaero_core::merge::merge_regions(&da, &db));
            if newer_wins != older_wins {
                pick = Some((name, a, b, newer_wins));
                break;
            }
        }
        let Some((name, a, b, expected)) = pick else {
            eprintln!("no conflicting corpus pair; skipping");
            return;
        };
        let (rx, rz, _) = xaero_core::naming::parse_region_filename(&name).unwrap();

        let mut req = q("Multiplayer_2b2t", "DIM-1", "mw$default");
        req.rx = rx;
        req.rz = rz;
        let lock = Mutex::new(());
        let merged_rel = format!("merged/world-map/Multiplayer_2b2t/DIM-1/mw$default/{name}");
        for (label, first, second) in [
            ("newer first", (&b, T2), (&a, T1)),
            ("older first", (&a, T1), (&b, T2)),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "xt-ingest-order-{}-{}",
                std::process::id(),
                label.replace(' ', "-")
            ));
            let _ = std::fs::remove_dir_all(&dir);
            store_upload(&dir, &lock, "P", &req, first.0, first.1).unwrap();
            store_upload(&dir, &lock, "Q", &req, second.0, second.1).unwrap();
            let merged = dir.join(&merged_rel);
            let stream =
                xaero_core::read_region_container(&std::fs::read(&merged).unwrap()).unwrap();
            assert_eq!(stream, expected, "{label}: newer tiles must win");
            let older_second_changed_it =
                first.1 == T2 && stream != xaero_core::read_region_container(first.0).unwrap();
            assert_eq!(
                crate::config::mtime_ms(&merged),
                if older_second_changed_it { T2 + 1 } else { T2 },
                "{label}: merged mtime"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
