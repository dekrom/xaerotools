//! xaerotools-server — local web server: embedded UI + tile/waypoint APIs.
//!
//! Tile identity: one Xaero region = one native tile at z=0 (512px).
//! Negative z zooms out (a tile covers 2^-z regions per axis): z in -3..=-1
//! composes child tiles; deeper zooms render instant coverage rectangles from
//! the filename index until a persistent pyramid exists.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::{Path as AxPath, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::serve::ListenerExt;
use axum::Router;
use include_dir::{include_dir, Dir};
use serde::Serialize;
use xaero_core::naming::Dimension;
use xaero_core::render::{ColorTable, RenderOpts};
use xaero_core::waypoints::{parse_waypoints_file, waypoint_color_rgb};
use xaero_scan::{index_regions, layer_dir, RegionIndex, World};

pub mod config;
mod highlights;
mod ingest;
mod live;
mod preview;
mod pyramid;

pub use ingest::safe_segment;

static WEBUI: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../../webui/dist");
static COLORTABLE: &[u8] = include_bytes!("../../../assets/colortable.bin");

const TILE: usize = 512;
/// Edge of a cached per-region thumbnail. 32px is the cell size at z=-4, so
/// every zoom from -4 outwards composes by downscaling thumbnails instead of
/// decoding regions. Deliberately keyed by the region's mtime rather than the
/// map generation: a live edit elsewhere in the map must not throw these away.
const THUMB: usize = 32;
/// Edge of the second, deep-zoom thumbnail tier. At z=-6 a region is an 8px
/// cell, so every zoom from -6 outwards composes from these. Sixteen times
/// smaller than a THUMB (256 B vs 4 KiB), which is what lets the deep-zoom
/// cache hold a whole million-region archive in RAM: the 32px tier alone
/// cannot, and evictions there were what made zoomed-out imagery flap between
/// renders and coverage rectangles.
const MIP: usize = 8;
/// What a thumbnail-tier entry costs beyond its pixels: the LRU node holding
/// the key, the hash slot and the Arc'd Vec. Charged on every put, so the two
/// tiers' byte budgets bound their real footprint.
const THUMB_ENTRY_OVERHEAD: usize = 192;
/// Byte budget of the MIP-tier cache: ~1.3M regions at 256 B of pixels plus
/// THUMB_ENTRY_OVERHEAD each.
const MIP_CACHE_BYTES: usize = 560 << 20;
/// Cold regions a single request will decode inline before it prefers to answer
/// with coverage rectangles and warm the rest in the background. Keeps the
/// worst-case tile latency bounded instead of blocking a viewer for a minute.
const WARM_SYNC_BUDGET: usize = 1024;
/// Cold regions past which a 32px-tier tile loads its whole bbox from the
/// pyramid store in one query instead of one lookup per region.
const PREFETCH_MIN: usize = 64;
/// Ceiling on how many regions one background warm-up job will render.
const WARM_JOB_CAP: usize = 8192;
/// Warm requests remembered at once, newest first. A request made while the
/// worker is busy queues instead of being dropped, so the area on screen
/// right now always gets its turn; only the oldest views lose their slot.
const WARM_QUEUE_CAP: usize = 16;
/// Regions rendered per warm chunk. Every finished chunk bumps the map
/// generation and tells viewers to refresh exactly those regions, so imagery
/// replaces coverage rectangles progressively instead of after the whole job.
const WARM_CHUNK: usize = 256;
/// Regions per side of a spatial bucket. Zoomed-out tiles are power-of-two
/// aligned, so a tile either sits inside one bucket or spans whole buckets —
/// either way the lookup is O(regions in range), never O(regions in map).
pub(crate) const BUCKET: i32 = 64;

#[derive(Clone)]
pub struct ServerConfig {
    pub roots: Vec<PathBuf>,
    pub bind: SocketAddr,
    /// Max encoded tiles kept in the in-memory LRU.
    pub tile_cache_entries: usize,
    /// Byte ceiling for the encoded-tile LRU.
    pub tile_cache_bytes: usize,
    /// Max region thumbnails kept for the zoomed-out pyramid.
    pub thumb_cache_entries: usize,
    /// Byte ceiling for the thumbnail cache.
    pub thumb_cache_bytes: usize,
    /// Require this password (cookie session) for every request. Meant for
    /// `--lan` mode; plain HTTP, so treat it as LAN/VPN protection only.
    pub password: Option<String>,
    /// Waypoint-vault database location (None = platform default).
    pub vault_path: Option<PathBuf>,
    /// Local 2b2t Atlas tile mirror (scripts/atlas-mirror.py output).
    /// None = platform default next to the vault; served only if present.
    pub atlas_dir: Option<PathBuf>,
    /// Persistent config (runtime roots + ingest tokens); None = platform
    /// default next to the vault.
    pub config_path: Option<PathBuf>,
    /// Where region uploads land (per-player backups + the merged tree);
    /// None = `ingest/` next to the config file. Must sit outside every
    /// scanned root — it is the one place the server writes region data.
    pub ingest_dir: Option<PathBuf>,
    /// Refuse cave-layer region uploads (`cave=N`) with 403 — the ingest
    /// trees then only ever hold surface data, whatever clients send.
    pub ingest_no_caves: bool,
    /// `(FROM, TO)`: region and highlight uploads naming world folder FROM
    /// are stored under TO. Friends' clients name that folder after how they
    /// reach the server, so the host folds the spellings into one map.
    pub ingest_aliases: Vec<(String, String)>,
    /// Require a bearer token from every ingest client, loopback included.
    /// The tokenless loopback exemption keys off the TCP peer address, which a
    /// reverse proxy on the same machine turns into "everyone".
    pub ingest_require_token: bool,
    /// Force the poll fallback instead of inotify watches.
    pub live_poll: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            roots: Vec::new(),
            bind: ([127, 0, 0, 1], 45746).into(),
            tile_cache_entries: 4096,
            tile_cache_bytes: 512 << 20,
            // A thumbnail is THUMB*THUMB*4 = 4 KiB plus THUMB_ENTRY_OVERHEAD,
            // so 256 MiB holds ~62k regions — enough to keep a whole browsing
            // session warm.
            thumb_cache_entries: 200_000,
            thumb_cache_bytes: 256 << 20,
            password: None,
            vault_path: None,
            atlas_dir: None,
            config_path: None,
            ingest_dir: None,
            ingest_no_caves: false,
            ingest_aliases: Vec::new(),
            ingest_require_token: false,
            live_poll: false,
        }
    }
}

pub struct WorldEntry {
    pub root: PathBuf,
    pub world: World,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MapId {
    world: usize,
    dim: usize,
    mw: usize,
    cave: Option<i32>,
    /// See-through-roof opacities (obsidian, snow) when the viewer asked for
    /// that view. Part of the map's identity because it is different imagery
    /// of the same regions: every tile, thumbnail and store row keys on it,
    /// so the two views cannot be served for one another.
    roof: Option<(u8, u8)>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TileKey {
    map: MapId,
    /// Set for highlight-overlay tiles: the XaeroPlus DB filename.
    db: Option<String>,
    /// Highlight-overlay tiles only: the RGB the rows were painted in. The
    /// colour is baked into the PNG, so it is part of the tile's identity —
    /// without it, recolouring an overlay would serve back the old colour.
    tint: u32,
    z: i32,
    x: i32,
    y: i32,
    stamp: u64,
}

type EncodedTile = Option<Arc<Vec<u8>>>; // None = empty/transparent (204)
type SharedDb = Arc<Mutex<xaero_db::HighlightDb>>;

/// A region's downscaled thumbnail. Keyed by mtime, so it stays valid until
/// that specific region is rewritten.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ThumbKey {
    map: MapId,
    rx: i32,
    rz: i32,
    mtime_ms: u64,
}

/// LRU with a byte budget as well as an entry cap. A 512x512 RGBA tile encodes
/// to a few hundred KB, so an entry-count-only bound let the cache reach
/// gigabytes on a real archive; each entry carries its own size so eviction
/// accounts exactly.
struct ByteLru<K: std::hash::Hash + Eq, V> {
    inner: lru::LruCache<K, (V, usize)>,
    bytes: usize,
    budget: usize,
    /// Bumped whenever a key leaves the cache (eviction or clear); replacing a
    /// key's value does not count.
    evictions: u64,
}

impl<K: std::hash::Hash + Eq, V> ByteLru<K, V> {
    fn new(entries: usize, budget: usize) -> Self {
        ByteLru {
            inner: lru::LruCache::new(NonZeroUsize::new(entries.max(64)).unwrap()),
            bytes: 0,
            budget: budget.max(8 << 20),
            evictions: 0,
        }
    }

    fn get(&mut self, k: &K) -> Option<&V> {
        self.inner.get(k).map(|(v, _)| v)
    }

    fn put(&mut self, k: K, v: V, size: usize) {
        let replacing = self.inner.contains(&k);
        if let Some((_, (_, old))) = self.inner.push(k, (v, size)) {
            self.bytes = self.bytes.saturating_sub(old);
            if !replacing {
                self.evictions += 1;
            }
        }
        self.bytes = self.bytes.saturating_add(size);
        while self.bytes > self.budget {
            match self.inner.pop_lru() {
                Some((_, (_, old))) => {
                    self.bytes = self.bytes.saturating_sub(old);
                    self.evictions += 1;
                }
                None => break,
            }
        }
    }

    fn clear(&mut self) {
        self.inner.clear();
        self.bytes = 0;
        self.evictions += 1;
    }

    fn evictions(&self) -> u64 {
        self.evictions
    }

    fn len(&self) -> usize {
        self.inner.len()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Lock order (never hold two across a call that takes a later one):
/// config -> watcher -> worlds -> indexes -> dbs -> inflight -> tiles. Slow
/// work (index builds, renders, rescans) must snapshot the worlds Arc and drop
/// the guard first.
pub struct AppState {
    worlds: RwLock<Arc<Vec<WorldEntry>>>,
    ct: ColorTable,
    indexes: RwLock<HashMap<MapId, MapCache>>,
    tiles: Mutex<ByteLru<TileKey, EncodedTile>>,
    /// Per-region thumbnails, the level-of-detail pyramid's storage. Survives
    /// map-generation bumps because its key carries the region's own mtime.
    thumbs: Mutex<ByteLru<ThumbKey, Arc<Vec<u8>>>>,
    /// Deep-zoom tier: MIP-sized (8px) per-region thumbnails, same keying.
    mips: Mutex<ByteLru<ThumbKey, Arc<Vec<u8>>>>,
    /// On-disk thumbnail store (None = unavailable; memory-only fallback).
    pyramid: Option<pyramid::PyramidStore>,
    /// The stamp of the last overzoom tile that rendered real imagery, per
    /// tile. When a re-render would fall back to coverage rectangles (cold
    /// caches after eviction or restart), the cached imagery at this stamp is
    /// served instead while the warm queue rebuilds — regions that were on
    /// screen must never dissolve into rectangles and "come back later".
    stale_stamps: Mutex<HashMap<(MapId, i32, i32, i32), u64>>,
    /// Regions that would not decode, newest first. A bad region leaves a hole
    /// in the map rather than failing the tile, so this is the only way the
    /// user finds out something is wrong; surfaced by /api/diagnostics.
    unreadable: Mutex<VecDeque<(String, String)>>,
    /// Tiles currently being rendered. A viewer that pans back and forth asks
    /// for the same expensive tile repeatedly; without this every request
    /// re-renders it in parallel and they all burn cores for one answer.
    inflight: Mutex<HashMap<TileKey, Arc<TileSlot>>>,
    /// Caps native (z=0) renders running at once. Each holds a decoded region
    /// and a 1 MiB RGBA buffer on its own blocking-pool thread, so without a
    /// cap peak memory follows however many distinct cold tiles clients ask
    /// for at once.
    native_renders: RenderGate,
    /// Region indexes currently being built, so the first zoomed-out view
    /// (six concurrent tile requests) runs one full-folder scan, not six.
    index_inflight: Mutex<HashMap<MapId, Arc<IndexSlot>>>,
    /// The thumbnail tier's eviction count as of the last bbox prefetch, per
    /// prefetch key. Everything this process stores goes into the RAM tier
    /// first, so the store can only hold a row the tier lacks after the tier
    /// dropped something: a repeat prefetch with an unchanged count is skipped.
    /// During a warm-up every re-fetch of a deep tile used to re-materialize
    /// the same (potentially huge) bbox from pyramid.db.
    prefetched: Mutex<HashMap<PrefetchKey, u64>>,
    /// Background pyramid warm-up queue: one worker thread, newest request
    /// first, so the zoom level being looked at right now is always the next
    /// thing rendered and a busy worker never makes a view lose its turn.
    warm: WarmQueue,
    /// Open read-only XaeroPlus DB handles, keyed by (world, db filename).
    dbs: Mutex<HashMap<(usize, String), SharedDb>>,
    /// Waypoint vault (None when it failed to open; viewer degrades).
    vault: Option<Arc<Mutex<xaero_db::vault::Vault>>>,
    /// Monotonic stamp allocator for overzoom tiles. Values never repeat, so
    /// an in-flight render inserting under an old stamp can never collide
    /// with a rebuilt map after /api/refresh or a roots rescan.
    generation: AtomicU64,
    /// Bumped by roots rescans that move a positional id and by /api/refresh.
    /// Watcher batches classified under an older epoch are dropped — MapId is
    /// positional.
    epoch: AtomicU64,
    /// Bumped by every roots rescan, including one that only appended to the
    /// world list (which leaves `epoch` alone). Stamps empty overlay tiles.
    worlds_version: AtomicU64,
    /// Local Atlas tile mirror root (None = not mirrored).
    atlas_dir: Option<PathBuf>,
    /// Datasets found in the mirror (dirs carrying a meta.json).
    atlas_sets: Vec<AtlasSet>,
    /// Merge tools write to disk, so they exist for the local user only:
    /// false whenever the server is password-protected (`--lan`).
    tools_enabled: bool,
    /// Keys the stand-in a password-mode viewer gets for a root's absolute
    /// path (`public_root`). Random per run, so it cannot be reversed by
    /// guessing likely home directories.
    path_key: std::hash::RandomState,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
    next_job: AtomicU64,
    live: live::LiveState,
    ingest: ingest::IngestState,
    preview: preview::PreviewState,
    /// Where region uploads are stored; its `players/*` and `merged` subdirs
    /// are served as auto-managed roots.
    ingest_dir: PathBuf,
    /// Refuse `cave=N` region uploads (see ServerConfig::ingest_no_caves).
    ingest_no_caves: bool,
    /// Whether a tokenless loopback peer may ingest as a self-declared player.
    /// Only while the server itself listens on loopback — under `--lan`, or
    /// behind a reverse proxy that makes every client a loopback peer, the
    /// address proves nothing — and not under `--ingest-require-token`.
    loopback_exempt: bool,
    /// The address the server listens on; an unspecified IP is `--lan`.
    listen: SocketAddr,
    /// Roots from --root flags: session-only, never persisted.
    cli_roots: Vec<PathBuf>,
    config_path: PathBuf,
    config: Mutex<ConfigCache>,
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    /// Recently changed regions, replayed onto freshly built indexes to close
    /// the change-lands-during-a-slow-index-build race.
    recent: Mutex<VecDeque<(MapId, i32, i32, std::time::Instant)>>,
}

struct MapCache {
    index: Arc<RegionIndex>,
    /// Cache stamp for this map's z<0 tiles; allocated from `generation`.
    gen: u64,
    /// Regions bucketed into a BUCKET x BUCKET grid so a zoomed-out tile can
    /// find what it covers without scanning the whole index.
    buckets: Arc<RegionBuckets>,
    /// When the index was cached. A change that landed just before already
    /// shows in it, so the live diff alone would never announce that change.
    built: std::time::Instant,
}

/// One bbox prefetch's identity: layer dir, tile origin, span, thumb tier.
type PrefetchKey = (String, i64, i64, i64, bool);

/// Regions grouped by BUCKET-sized grid cell.
pub(crate) type RegionBuckets = HashMap<(i32, i32), Vec<(i32, i32)>>;

/// Buckets every indexed region by its BUCKET-sized grid cell.
pub(crate) fn build_buckets(index: &RegionIndex) -> RegionBuckets {
    let mut out: RegionBuckets = HashMap::new();
    for &(rx, rz) in index.entries.keys() {
        out.entry((rx.div_euclid(BUCKET), rz.div_euclid(BUCKET)))
            .or_default()
            .push((rx, rz));
    }
    out
}

struct ConfigCache {
    file: config::FileConfig,
    /// (mtime, length) of the file the cache was loaded from.
    stamp: (u64, u64),
    last_stat: std::time::Instant,
}

/// A background tool run (merge plan/apply). Polled via /api/jobs/{id}.
struct Job {
    started: std::time::Instant,
    state: Mutex<JobState>,
}

enum JobState {
    Running,
    Done(serde_json::Value),
    Failed(String),
}

fn spawn_job<F>(st: &Arc<AppState>, work: F) -> u64
where
    F: FnOnce() -> Result<serde_json::Value, String> + Send + 'static,
{
    let id = st.next_job.fetch_add(1, Ordering::Relaxed);
    let job = Arc::new(Job {
        started: std::time::Instant::now(),
        state: Mutex::new(JobState::Running),
    });
    st.jobs.lock().unwrap().insert(id, job.clone());
    tokio::task::spawn_blocking(move || {
        let result = work();
        *job.state.lock().unwrap() = match result {
            Ok(v) => JobState::Done(v),
            Err(e) => JobState::Failed(e),
        };
    });
    id
}

async fn api_job(State(st): State<Arc<AppState>>, AxPath(id): AxPath<u64>) -> Response {
    let Some(job) = st.jobs.lock().unwrap().get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let elapsed_ms = job.started.elapsed().as_millis() as u64;
    let body = match &*job.state.lock().unwrap() {
        JobState::Running => serde_json::json!({ "state": "running", "elapsedMs": elapsed_ms }),
        JobState::Done(v) => {
            serde_json::json!({ "state": "done", "elapsedMs": elapsed_ms, "result": v })
        }
        JobState::Failed(e) => {
            serde_json::json!({ "state": "failed", "elapsedMs": elapsed_ms, "error": e })
        }
    };
    axum::Json(body).into_response()
}

#[derive(serde::Deserialize)]
struct MergeRequest {
    a: String,
    b: String,
    out: String,
    #[serde(default)]
    apply: bool,
    #[serde(default)]
    prefer: Option<String>,
    #[serde(default, rename = "autoAlias")]
    auto_alias: bool,
    #[serde(default)]
    aliases: Vec<(String, String)>,
}

async fn api_tools_merge(
    State(st): State<Arc<AppState>>,
    axum::Json(req): axum::Json<MergeRequest>,
) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "merge tools are local-only (disabled under --lan)",
        )
            .into_response();
    }
    if req.a.trim().is_empty() || req.b.trim().is_empty() || req.out.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "a, b and out are required").into_response();
    }
    let opts = xaero_merge::MergeOptions {
        apply: req.apply,
        prefer: match req.prefer.as_deref() {
            Some("a") => xaero_merge::Prefer::A,
            Some("b") => xaero_merge::Prefer::B,
            _ => xaero_merge::Prefer::Mtime,
        },
        // Resuming is a terminal recovery step for an interrupted run; the
        // Tools tab still requires a fresh, empty output directory.
        resume: false,
        servers: Vec::new(),
        aliases: req.aliases,
        auto_alias: req.auto_alias,
        compat: false,
        progress: false,
    };
    let (a, b, out) = (
        PathBuf::from(req.a),
        PathBuf::from(req.b),
        PathBuf::from(req.out),
    );
    let id = spawn_job(&st, move || {
        let report = xaero_merge::merge_to_output(&a, &b, &out, &opts)?;
        // The Tools tab lists per-unit merge_errors but has no place for
        // these two lists: failing the job is what keeps them on screen and
        // keeps Apply locked after a dry run that hit them.
        let unlisted: Vec<&str> = report
            .copy_errors
            .iter()
            .chain(&report.db_errors)
            .map(String::as_str)
            .collect();
        if !unlisted.is_empty() {
            // An applied run got to its end: the output is there, minus these.
            let done = if report.applied {
                format!("merge written to {}, except: ", out.display())
            } else {
                String::new()
            };
            return Err(done + &unlisted.join("; "));
        }
        serde_json::to_value(&report).map_err(|e| e.to_string())
    });
    axum::Json(serde_json::json!({ "job": id })).into_response()
}

#[derive(serde::Deserialize)]
struct DbMergeRequest {
    base: String,
    sources: Vec<String>,
    out: String,
    #[serde(default)]
    apply: bool,
}

async fn api_tools_dbmerge(
    State(st): State<Arc<AppState>>,
    axum::Json(req): axum::Json<DbMergeRequest>,
) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "merge tools are local-only (disabled under --lan)",
        )
            .into_response();
    }
    if req.base.trim().is_empty() || req.sources.is_empty() || req.out.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            "base, sources and out are required",
        )
            .into_response();
    }
    let base = PathBuf::from(req.base);
    let out = PathBuf::from(req.out);
    let sources: Vec<PathBuf> = req.sources.iter().map(PathBuf::from).collect();
    let apply = req.apply;
    let id = spawn_job(&st, move || {
        // The same call as the CLI's `db-merge -o`: sources and base are
        // never modified; apply merges into a fresh copy of base at `out`.
        let source_refs: Vec<&Path> = sources.iter().map(|p| p.as_path()).collect();
        let report = xaero_db::merge::merge_databases(&base, &source_refs, Some(&out), apply)?;
        serde_json::to_value(report).map_err(|e| e.to_string())
    });
    axum::Json(serde_json::json!({ "job": id })).into_response()
}

/// One mirrored Atlas tile pyramid, described by its meta.json.
#[derive(Serialize, serde::Deserialize, Clone)]
struct AtlasSet {
    /// Which dimension it depicts: "overworld" | "the_nether" | "the_end".
    dim: String,
    /// URL path of the dataset below /atlas/, e.g. "Overworld/256k/day".
    #[serde(default)]
    url: String,
    /// World coordinate of the pyramid's top-left corner (blocks).
    #[serde(rename = "originX")]
    origin_x: i64,
    #[serde(rename = "originZ")]
    origin_z: i64,
    /// Blocks covered by one 256px tile at zMax.
    #[serde(rename = "bptMax")]
    bpt_max: i64,
    #[serde(rename = "zMin")]
    z_min: i32,
    #[serde(rename = "zMax")]
    z_max: i32,
}

/// Finds mirrored Atlas datasets: any directory (depth <= 4) with a meta.json.
fn scan_atlas_sets(root: &Path, rel: &str, depth: u32, out: &mut Vec<AtlasSet>) {
    let dir = root.join(rel);
    let meta = dir.join("meta.json");
    if let Ok(text) = std::fs::read_to_string(&meta) {
        match serde_json::from_str::<AtlasSet>(&text) {
            Ok(mut set) => {
                set.url = rel.replace('\\', "/");
                out.push(set);
                return;
            }
            Err(e) => eprintln!("atlas: bad {}: {e}", meta.display()),
        }
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in entries.filter_map(|e| e.ok()) {
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            let name = e.file_name().to_string_lossy().to_string();
            let sub = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            scan_atlas_sets(root, &sub, depth - 1, out);
        }
    }
}

/// Parses every live waypoint file across the scanned worlds into vault
/// batches. Shared by the server startup sync, the sync endpoint and the CLI.
pub fn collect_vault_batches(worlds: &[WorldEntry]) -> Vec<xaero_db::vault::VaultBatch> {
    let mut batches = Vec::new();
    for we in worlds {
        for (dim_folder, path) in &we.world.waypoint_files {
            let Some(dim) = Dimension::from_minimap_folder(dim_folder) else {
                continue;
            };
            // Not `read_to_string`: one byte an old Windows build wrote in the
            // system's code page would skip the file, and the vault would
            // file all its waypoints as deleted in game.
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let parsed = parse_waypoints_file(&String::from_utf8_lossy(&bytes));
            batches.push(xaero_db::vault::VaultBatch {
                world: we.world.id.clone(),
                dim_key: dim.resource_key(),
                mw_file: path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default(),
                source: we.root.display().to_string(),
                waypoints: parsed.waypoints,
            });
        }
    }
    batches
}

pub fn vault_sync_now(
    vault: &Mutex<xaero_db::vault::Vault>,
    worlds: &[WorldEntry],
) -> Result<xaero_db::vault::VaultSyncReport, String> {
    let batches = collect_vault_batches(worlds);
    vault.lock().unwrap().sync(&batches, now_ms() as i64)
}

pub fn discover_worlds(roots: &[PathBuf]) -> Vec<WorldEntry> {
    let mut out = Vec::new();
    for root in roots {
        for world in xaero_scan::discover_root(root) {
            // Found for the merge's sake only: waypoints from before the mod
            // had dimension folders, which there is no map to show on.
            if world.world_map_path.is_none() && world.waypoint_files.is_empty() {
                continue;
            }
            out.push(WorldEntry {
                root: root.clone(),
                world,
            });
        }
    }
    out
}

/// Best-effort canonicalization (falls back to the path as given) so watcher
/// event paths, config roots and CLI roots all compare equal.
pub(crate) fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// `canon` for a path the server will create later: the deepest ancestor that
/// exists is resolved and the rest re-joined, so a first run with a relative
/// or symlinked path already stores what later runs will, without writing
/// anything before the overlap checks have passed.
fn canon_planned(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut tail = Vec::new();
    let mut at = abs.as_path();
    loop {
        if let Ok(mut resolved) = std::fs::canonicalize(at) {
            resolved.extend(tail.iter().rev());
            return resolved;
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                at = parent;
            }
            _ => return abs,
        }
    }
}

pub async fn run(config: ServerConfig) -> Result<(), String> {
    let config_path = canon_planned(
        &config
            .config_path
            .clone()
            .unwrap_or_else(config::default_config_path),
    );
    let file_config = config::load(&config_path)?;
    let cli_roots: Vec<PathBuf> = config.roots.iter().map(|r| canon(r)).collect();
    let mut roots = cli_roots.clone();
    for r in &file_config.roots {
        let c = canon(r);
        if !roots.contains(&c) {
            roots.push(c);
        }
    }
    // The config is the one file the server writes; it must never live
    // inside a scanned root (roots are observed, never written).
    for root in &roots {
        if config_path.starts_with(root) {
            return Err(format!(
                "config {} is inside root {} — pass --config with a path outside every root",
                config_path.display(),
                root.display()
            ));
        }
    }
    // Region uploads are the one place the server writes region data; that
    // dir must stay disjoint from the user's own (read-only) roots.
    let ingest_dir = canon_planned(&config.ingest_dir.clone().unwrap_or_else(|| {
        config_path
            .parent()
            .map(|d| d.join("ingest"))
            .unwrap_or_else(|| PathBuf::from("ingest"))
    }));
    if config_path.starts_with(&ingest_dir) {
        return Err(format!(
            "config {} is inside the ingest dir {} — pass --ingest-dir a path of its own",
            config_path.display(),
            ingest_dir.display()
        ));
    }
    for root in &roots {
        if ingest_dir.starts_with(root) || root.starts_with(&ingest_dir) {
            return Err(format!(
                "ingest dir {} overlaps root {} — pass --ingest-dir a path outside every root",
                ingest_dir.display(),
                root.display()
            ));
        }
    }
    let ingest_root_list = ingest::ingest_roots(&ingest_dir);
    if !ingest_root_list.is_empty() {
        eprintln!(
            "region ingest ({}): {} uploaded root(s)",
            ingest_dir.display(),
            ingest_root_list.len()
        );
    }
    for r in ingest_root_list {
        let c = canon(&r);
        if !roots.contains(&c) {
            roots.push(c);
        }
    }
    let worlds = discover_worlds(&roots);
    let ct = ColorTable::parse(COLORTABLE).map_err(|e| format!("color table: {e}"))?;
    let vault_path = config
        .vault_path
        .clone()
        .unwrap_or_else(xaero_db::vault::default_vault_path);
    let vault = match xaero_db::vault::Vault::open(&vault_path) {
        Ok(v) => Some(Arc::new(Mutex::new(v))),
        Err(e) => {
            eprintln!("waypoint vault unavailable ({e}) — archived waypoints disabled");
            None
        }
    };
    // Atlas mirror: explicit dir, or the platform default next to the vault.
    let atlas_dir = config
        .atlas_dir
        .clone()
        .or_else(|| {
            Some(
                xaero_db::vault::default_vault_path()
                    .parent()?
                    .join("atlas"),
            )
        })
        .filter(|d| d.is_dir());
    let mut atlas_sets = Vec::new();
    if let Some(dir) = &atlas_dir {
        scan_atlas_sets(dir, "", 4, &mut atlas_sets);
        eprintln!(
            "atlas mirror ({}): {} dataset(s)",
            dir.display(),
            atlas_sets.len()
        );
    }
    // Persistent thumbnail store next to the config (never inside a root).
    let pyramid_path = config_path
        .parent()
        .map(|d| d.join("pyramid.db"))
        .unwrap_or_else(|| PathBuf::from("pyramid.db"));
    let pyramid = match pyramid::PyramidStore::open(&pyramid_path) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("pyramid store unavailable ({e}) — zoomed-out thumbnails will not persist");
            None
        }
    };
    let (fs_tx, fs_rx) = tokio::sync::mpsc::unbounded_channel();
    let state = Arc::new(AppState {
        worlds: RwLock::new(Arc::new(worlds)),
        ct,
        indexes: RwLock::new(HashMap::new()),
        tiles: Mutex::new(ByteLru::new(
            config.tile_cache_entries.max(64),
            config.tile_cache_bytes,
        )),
        thumbs: Mutex::new(ByteLru::new(
            config.thumb_cache_entries.max(1024),
            config.thumb_cache_bytes,
        )),
        mips: Mutex::new(ByteLru::new(2_000_000, MIP_CACHE_BYTES)),
        pyramid,
        stale_stamps: Mutex::new(HashMap::new()),
        unreadable: Mutex::new(VecDeque::new()),
        inflight: Mutex::new(HashMap::new()),
        native_renders: RenderGate::new(
            std::thread::available_parallelism().map_or(8, |n| n.get() * 2),
        ),
        index_inflight: Mutex::new(HashMap::new()),
        prefetched: Mutex::new(HashMap::new()),
        warm: WarmQueue {
            jobs: Mutex::new(VecDeque::new()),
            running: AtomicBool::new(false),
        },
        dbs: Mutex::new(HashMap::new()),
        vault,
        // Seeded per run: browsers keep tiles across server restarts and
        // revalidate them by ETag, which carries this stamp. A counter that
        // restarted at 1 would hand a stale tile from the last session a 304.
        generation: AtomicU64::new(now_ms() << 16),
        epoch: AtomicU64::new(1),
        worlds_version: AtomicU64::new(1),
        atlas_dir,
        atlas_sets,
        tools_enabled: config.password.is_none(),
        path_key: std::hash::RandomState::new(),
        jobs: Mutex::new(HashMap::new()),
        next_job: AtomicU64::new(1),
        live: live::LiveState::new(fs_tx),
        ingest: ingest::IngestState::new(config.ingest_aliases.iter().cloned().collect()),
        preview: preview::PreviewState::new(),
        ingest_dir,
        ingest_no_caves: config.ingest_no_caves,
        loopback_exempt: config.bind.ip().is_loopback()
            && config.password.is_none()
            && !config.ingest_require_token,
        listen: config.bind,
        cli_roots,
        config: Mutex::new(ConfigCache {
            file: file_config,
            stamp: config::file_stamp(&config_path),
            last_stat: std::time::Instant::now(),
        }),
        config_path,
        watcher: Mutex::new(None),
        recent: Mutex::new(VecDeque::new()),
    });

    // Waypoints get backed up into the vault on every start, automatically.
    if let Some(vault) = &state.vault {
        let worlds = state.worlds.read().unwrap().clone();
        match vault_sync_now(vault, &worlds) {
            Ok(r) => eprintln!(
                "waypoint vault ({}): {} live waypoints synced, {} new, {} archived total",
                vault_path.display(),
                r.seen,
                r.added,
                r.archived_total
            ),
            Err(e) => eprintln!("waypoint vault sync failed: {e}"),
        }
    }

    tokio::spawn(live::debounce_loop(state.clone(), fs_rx));
    tokio::spawn(preview::expire_loop(state.clone()));
    start_watching(&state, config.live_poll);
    tokio::spawn(live::structure_loop(state.clone()));
    let sweep_dir = state.ingest_dir.clone();
    tokio::task::spawn_blocking(move || ingest::sweep_stale_temps(&sweep_dir));

    let mut app = Router::new()
        .route("/", get(ui_index))
        .route("/{*path}", get(ui_asset))
        .route("/api/state", get(api_state))
        .route("/api/waypoints/{w}", get(api_waypoints))
        .route("/api/vault/sync", post(api_vault_sync))
        .route("/api/refresh", post(api_refresh))
        .route("/api/diagnostics", get(api_diagnostics))
        .route(
            "/api/atlas/locations",
            get(api_atlas_locations_get).put(api_atlas_locations_put),
        )
        .route("/api/tools/merge", post(api_tools_merge))
        .route("/api/tools/dbmerge", post(api_tools_dbmerge))
        .route("/api/jobs/{id}", get(api_job))
        .route(
            "/api/roots",
            get(api_roots_get)
                .post(api_roots_add)
                .delete(api_roots_remove),
        )
        .route(
            "/api/tokens",
            get(api_tokens_get)
                .post(api_tokens_generate)
                .delete(api_tokens_revoke),
        )
        .route("/api/fs/list", get(api_fs_list))
        .route("/api/players", delete(api_players_remove))
        .route("/ws/live", get(live::ws_live))
        .route("/ingest/v1/position", post(live::ingest_position))
        .route(
            "/ingest/v1/region",
            post(ingest::ingest_region).layer(axum::extract::DefaultBodyLimit::max(
                ingest::REGION_BODY_MAX,
            )),
        )
        .route(
            "/ingest/v1/highlights",
            post(highlights::ingest_highlights).layer(axum::extract::DefaultBodyLimit::max(
                highlights::HIGHLIGHT_BODY_MAX,
            )),
        )
        .route(
            "/ingest/v1/preview",
            post(preview::ingest_preview).layer(axum::extract::DefaultBodyLimit::max(
                preview::PREVIEW_BODY_MAX,
            )),
        )
        // Without this a POST falls through to the GET-only asset route and
        // answers 405; a client takes 404 as "this server has no such route".
        .route(
            "/ingest/{*rest}",
            axum::routing::any(|| async { StatusCode::NOT_FOUND }),
        )
        .route("/preview/{dim}/{z}/{x}/{y}", get(preview::preview_tile))
        .route("/tiles/{w}/{d}/{m}/{layer}/{z}/{x}/{y}", get(tile))
        .route("/hl/{w}/{db}/{d}/{z}/{x}/{y}", get(highlight_tile))
        .route("/atlas/{*path}", get(atlas_asset))
        .with_state(state);

    if config.password.is_none() {
        // Local mode has no auth at all, so pin the Host header to loopback:
        // this kills DNS-rebinding pages that resolve to 127.0.0.1 and would
        // otherwise become same-origin for the whole API.
        app = app.layer(axum::middleware::from_fn(require_local_host));
    }

    if let Some(password) = &config.password {
        if password.len() < 4 {
            return Err("password must be at least 4 characters".into());
        }
        let auth = Arc::new(auth::Auth::new(password.clone()));
        app = Router::new()
            .route("/login", get(auth::login_page).post(auth::login_submit))
            .fallback_service(app.layer(axum::middleware::from_fn_with_state(
                auth.clone(),
                auth::require_session,
            )))
            .with_state(auth);
    }

    let listener = CappedListener {
        inner: bind_listener(config.bind).map_err(|e| format!("bind {}: {e}", config.bind))?,
        slots: PeerSlots::default(),
    };
    // ConnectInfo carries the peer address into the ingest handlers, where
    // loopback connections are exempt from the bearer-token requirement, and
    // into the login throttle. The no-op tap_io is what makes it available:
    // axum provides ConnectInfo<SocketAddr> for TcpListener and TapIo only.
    axum::serve(
        listener.tap_io(|_| {}),
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .map_err(|e| e.to_string())
}

/// The listening socket as TcpListener::bind makes it, plus keepalive:
/// accepted sockets inherit it, so a peer that vanished without closing
/// (laptop asleep, VPN dropped) is eventually reaped instead of holding a
/// descriptor forever.
fn bind_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let socket = if addr.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    // Not on Windows, where the flag lets another socket take a port in use.
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.set_keepalive(true)?;
    socket.bind(addr)?;
    socket.listen(128)
}

/// Connections one non-loopback address may hold open at once. A browser
/// keeps about six per server and the addon a few; the cap only stops one
/// peer from taking every file descriptor the process may open.
const PEER_CONN_CAP: u32 = 64;

/// Open connections per peer address.
#[derive(Clone, Default)]
struct PeerSlots(Arc<Mutex<HashMap<std::net::IpAddr, u32>>>);

impl PeerSlots {
    /// A slot for one more connection from `ip`, or None at the cap.
    fn take(&self, ip: std::net::IpAddr) -> Option<PeerSlot> {
        let mut open = self.0.lock().unwrap();
        let n = open.entry(ip).or_insert(0);
        if *n >= PEER_CONN_CAP {
            return None;
        }
        *n += 1;
        Some(PeerSlot {
            slots: self.clone(),
            ip,
        })
    }
}

/// Held by a connection for its lifetime; gives the slot back on drop.
struct PeerSlot {
    slots: PeerSlots,
    ip: std::net::IpAddr,
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        let mut open = self.slots.0.lock().unwrap();
        if let Some(n) = open.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.ip);
            }
        }
    }
}

/// The TCP listener with PEER_CONN_CAP applied. Loopback is exempt: behind a
/// reverse proxy on the same machine every client is 127.0.0.1, and the
/// per-peer cap would become a global one.
struct CappedListener {
    inner: tokio::net::TcpListener,
    slots: PeerSlots,
}

impl axum::serve::Listener for CappedListener {
    type Io = CappedIo;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (CappedIo, SocketAddr) {
        loop {
            // The TcpListener impl already retries and backs off on errors.
            let (stream, addr) = axum::serve::Listener::accept(&mut self.inner).await;
            let ip = addr.ip().to_canonical();
            let slot = if ip.is_loopback() {
                None
            } else {
                match self.slots.take(ip) {
                    Some(slot) => Some(slot),
                    // Over the cap: dropping the stream closes it.
                    None => continue,
                }
            };
            return (
                CappedIo {
                    stream,
                    _slot: slot,
                },
                addr,
            );
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

/// An accepted connection, holding its peer's slot until it closes.
struct CappedIo {
    stream: tokio::net::TcpStream,
    _slot: Option<PeerSlot>,
}

impl tokio::io::AsyncRead for CappedIo {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for CappedIo {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// Arms inotify watches over the known map directories with the poll loop as
/// fallback; a watchdog demotes a watcher that registers fine but never fires
/// (the ntfs3 worry). Detached: registration (a syscall per known dir, no
/// tree walk) must never delay startup or a rescan response.
fn start_watching(st: &Arc<AppState>, force_poll: bool) {
    if force_poll {
        eprintln!("live: poll mode (--live-poll)");
        tokio::spawn(live::poll_loop(st.clone()));
        return;
    }
    let st2 = st.clone();
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let worlds = st2.worlds.read().unwrap().clone();
        match live::arm_watcher(&st2, &worlds) {
            Ok(n) => {
                eprintln!("live: watching {n} map folder(s) for changes");
                handle.spawn(live::watchdog_loop(st2.clone()));
            }
            Err(e) => {
                eprintln!("live: watch setup failed ({e}) — falling back to poll mode");
                handle.spawn(live::poll_loop(st2.clone()));
            }
        }
    });
}

async fn require_local_host(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()));
    if !host.as_deref().map(host_is_local).unwrap_or(false) {
        (StatusCode::FORBIDDEN, "host not allowed").into_response()
    } else if cross_site_write(&req) {
        (StatusCode::FORBIDDEN, "cross-origin request rejected").into_response()
    } else {
        next.run(req).await
    }
}

/// A state-changing request sent by another site's page. Routes with a JSON
/// body are already covered by the CORS preflight the server never answers;
/// a bodyless POST (refresh, vault sync) needs none, so its Origin is checked
/// here. Ingest makes its own checks.
fn cross_site_write(req: &Request) -> bool {
    !matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && !req.uri().path().starts_with("/ingest")
        && !live::origin_ok(req.headers())
}

fn host_is_local(host: &str) -> bool {
    let bare = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
    };
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

// ------------------------------------------------------------- root config --

/// The roots a rescan discovers: CLI, then persisted, then ingest-managed.
pub(crate) fn served_roots(st: &AppState) -> Vec<PathBuf> {
    let mut roots = st.cli_roots.clone();
    {
        let cache = st.config.lock().unwrap();
        for r in &cache.file.roots {
            let c = canon(r);
            if !roots.contains(&c) {
                roots.push(c);
            }
        }
    }
    for r in ingest::ingest_roots(&st.ingest_dir) {
        let c = canon(&r);
        if !roots.contains(&c) {
            roots.push(c);
        }
    }
    roots
}

/// Rebuilds the world list from CLI + persisted + ingest roots and installs
/// it (see `apply_worlds`).
pub(crate) async fn rescan_roots(st: &Arc<AppState>) {
    let roots = served_roots(st);
    let worlds = tokio::task::spawn_blocking(move || discover_worlds(&roots))
        .await
        .unwrap_or_default();
    apply_worlds(st, worlds);
}

/// Whether every positional id of `old` names the same folder in `new`: the
/// same worlds at the same indices, each with its dimensions (behaving as the
/// same dimension type) and their multiworlds in the same order, still holding
/// every cave layer and database it had. New worlds, dimensions and
/// multiworlds may only follow the existing ones; cave layers and databases
/// are carried by value and name, so those may be added anywhere. Both
/// directions together mean the two lists have the same shape.
pub(crate) fn keeps_positions(old: &[WorldEntry], new: &[WorldEntry]) -> bool {
    new.len() >= old.len()
        && old.iter().zip(new).all(|(o, n)| {
            o.root == n.root
                && o.world.id == n.world.id
                && o.world.world_map_path == n.world.world_map_path
                && o.world
                    .databases
                    .iter()
                    .all(|db| n.world.databases.contains(db))
                && n.world.dims.len() >= o.world.dims.len()
                && o.world.dims.iter().zip(&n.world.dims).all(|(od, nd)| {
                    od.folder == nd.folder
                        && od.dimension_type() == nd.dimension_type()
                        && nd.multiworlds.len() >= od.multiworlds.len()
                        && od.multiworlds.iter().zip(&nd.multiworlds).all(|(om, nm)| {
                            om.id == nm.id
                                && om.cave_layers.iter().all(|c| nm.cave_layers.contains(c))
                        })
                })
        })
}

/// Installs a freshly discovered world list and tells clients to resync.
///
/// When the new list only adds to the installed one (`keeps_positions`),
/// every MapId still names the folder it named, so region indexes, tile and
/// thumbnail caches, stale-imagery stamps and watcher batches in flight all
/// stay valid: the list is swapped, the new folders are watched and the
/// database handles are reopened, nothing more. On a 1M-region archive served
/// next to the ingest tree, that is what
/// keeps a friend's first upload into a new layer from costing every viewer a
/// full re-stat of the archive.
///
/// Otherwise ids moved and every positional cache goes. The epoch is bumped on
/// both sides of the swap while the list is write-locked, so a batch that read
/// it before or during the swap cannot pair it with the old list and survive.
pub(crate) fn apply_worlds(st: &Arc<AppState>, worlds: Vec<WorldEntry>) {
    let new = Arc::new(worlds);
    let appended_to = {
        let mut installed = st.worlds.write().unwrap();
        let keeps = keeps_positions(&installed, &new);
        if !keeps {
            st.epoch.fetch_add(1, Ordering::SeqCst);
        }
        let old = std::mem::replace(&mut *installed, new.clone());
        if !keeps {
            st.epoch.fetch_add(1, Ordering::SeqCst);
        }
        st.worlds_version.fetch_add(1, Ordering::SeqCst);
        keeps.then_some(old)
    };
    match appended_to {
        Some(old) => {
            // A handle keeps the table list it opened with, and this rescan
            // may be what lists the dimension a database just got a table for.
            st.dbs.lock().unwrap().clear();
            live::watch_added(st, &old, &new)
        }
        None => {
            st.indexes.write().unwrap().clear();
            st.dbs.lock().unwrap().clear();
            st.tiles.lock().unwrap().clear();
            // MapId is positional: stale-imagery stamps from the old world list
            // must not resolve against the new one. The thumbnail tiers are
            // positional too — an mtime collision across reordered worlds
            // (copied archives preserve mtimes) would paint the wrong world's
            // imagery — and re-warming from the pyramid store is cheap, so they
            // go as well.
            st.stale_stamps.lock().unwrap().clear();
            st.thumbs.lock().unwrap().clear();
            st.mips.lock().unwrap().clear();
            st.prefetched.lock().unwrap().clear();
            st.generation.fetch_add(1, Ordering::Relaxed);
            if st.watcher.lock().unwrap().is_some() {
                start_watching(st, false);
            }
        }
    }
    live::emit_state_changed(st);
}

#[derive(Serialize)]
struct RootJson {
    path: String,
    /// "cli" roots come from --root flags and survive only via those flags.
    origin: &'static str,
    worlds: usize,
}

fn roots_json(st: &AppState) -> Vec<RootJson> {
    let worlds = st.worlds.read().unwrap().clone();
    let persisted = st.config.lock().unwrap().file.roots.clone();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let ingest_roots = ingest::ingest_roots(&st.ingest_dir);
    for (root, origin) in st
        .cli_roots
        .iter()
        .map(|r| (r.clone(), "cli"))
        .chain(persisted.iter().map(|r| (canon(r), "config")))
        .chain(ingest_roots.iter().map(|r| (canon(r), "ingest")))
    {
        if !seen.insert(root.clone()) {
            continue;
        }
        out.push(RootJson {
            worlds: worlds.iter().filter(|w| w.root == root).count(),
            path: root.display().to_string(),
            origin,
        });
    }
    out
}

async fn api_roots_get(State(st): State<Arc<AppState>>) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "root management is local-only (disabled under --lan)",
        )
            .into_response();
    }
    axum::Json(roots_json(&st)).into_response()
}

#[derive(serde::Deserialize)]
struct RootRequest {
    path: String,
}

/// Adds a root and persists it. Mutations re-read the config from disk first
/// (read-merge-write) so a `tokens generate` between our load and this save
/// is never clobbered.
async fn api_roots_add(
    State(st): State<Arc<AppState>>,
    axum::Json(req): axum::Json<RootRequest>,
) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "root management is local-only (disabled under --lan)",
        )
            .into_response();
    }
    let p = PathBuf::from(req.path.trim());
    if !p.is_absolute() {
        return (StatusCode::BAD_REQUEST, "path must be absolute").into_response();
    }
    let p = canon(&p);
    if !p.is_dir() {
        return (StatusCode::BAD_REQUEST, "not a directory").into_response();
    }
    if st.config_path.starts_with(&p) {
        return (
            StatusCode::BAD_REQUEST,
            "refusing a root that contains the server config",
        )
            .into_response();
    }
    // The same rule startup enforces: persisting an overlapping root here
    // would make the next `serve` refuse to start.
    if st.ingest_dir.starts_with(&p) || p.starts_with(&st.ingest_dir) {
        return (
            StatusCode::BAD_REQUEST,
            "refusing a root that overlaps the ingest dir (the server would not start with it)",
        )
            .into_response();
    }
    {
        let mut cache = st.config.lock().unwrap();
        // File lock: a concurrent `tokens generate` must not be clobbered.
        let fallback = cache.file.clone();
        let saved = config::with_file_lock(&st.config_path, || {
            let mut fresh = config::load(&st.config_path).unwrap_or(fallback);
            if !fresh.roots.iter().any(|r| canon(r) == p) && !st.cli_roots.contains(&p) {
                fresh.roots.push(p.clone());
                config::save(&st.config_path, &fresh)?;
            }
            // Stamped under the lock: a CLI save right after it releases must
            // still look newer than this cache, or it would never be loaded.
            Ok::<_, String>((fresh, config::file_stamp(&st.config_path)))
        });
        let (fresh, stamp) = match saved {
            Ok(v) => v,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        };
        cache.stamp = stamp;
        cache.file = fresh;
    }
    // Behind the gate the folder check holds: a check that listed the roots
    // before this change must not install its list after this rescan.
    let _gate = st.ingest.rescan_gate.lock().await;
    rescan_roots(&st).await;
    axum::Json(roots_json(&st)).into_response()
}

async fn api_roots_remove(
    State(st): State<Arc<AppState>>,
    axum::Json(req): axum::Json<RootRequest>,
) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "root management is local-only (disabled under --lan)",
        )
            .into_response();
    }
    let p = canon(&PathBuf::from(req.path.trim()));
    if st.cli_roots.contains(&p) {
        return (
            StatusCode::BAD_REQUEST,
            "this root comes from a --root flag; restart without it to remove it",
        )
            .into_response();
    }
    if p.starts_with(&st.ingest_dir) {
        return (
            StatusCode::BAD_REQUEST,
            "this root is managed by region ingest; delete its folder on disk to remove it",
        )
            .into_response();
    }
    let removed;
    {
        let mut cache = st.config.lock().unwrap();
        let fallback = cache.file.clone();
        let saved = config::with_file_lock(&st.config_path, || {
            let mut fresh = config::load(&st.config_path).unwrap_or(fallback);
            let before = fresh.roots.len();
            fresh.roots.retain(|r| canon(r) != p);
            let removed = fresh.roots.len() != before;
            if removed {
                config::save(&st.config_path, &fresh)?;
            }
            Ok::<_, String>((fresh, removed, config::file_stamp(&st.config_path)))
        });
        let (fresh, stamp) = match saved {
            Ok((f, r, s)) => {
                removed = r;
                (f, s)
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        };
        cache.stamp = stamp;
        cache.file = fresh;
    }
    if !removed {
        return (StatusCode::NOT_FOUND, "no such root").into_response();
    }
    let _gate = st.ingest.rescan_gate.lock().await;
    rescan_roots(&st).await;
    axum::Json(roots_json(&st)).into_response()
}

// ---------------------------------------------------------- ingest tokens --

/// What the UI may know about a token: never the token itself, only the same
/// player/prefix/age triple `xaerotools tokens list` prints.
#[derive(Serialize)]
struct TokenJson {
    player: String,
    prefix: String,
    #[serde(rename = "createdMs")]
    created_ms: u64,
}

fn tokens_json(cfg: &config::FileConfig) -> Vec<TokenJson> {
    let mut out: Vec<TokenJson> = cfg
        .tokens
        .iter()
        .map(|t| TokenJson {
            player: t.player.clone(),
            prefix: t.token.chars().take(8).collect(),
            created_ms: t.created_ms,
        })
        .collect();
    out.sort_by(|a, b| a.player.cmp(&b.player));
    out
}

/// Token management is minting credentials, so it follows the roots rule:
/// local-only, disabled under --lan (use the `tokens` CLI on the server box).
fn tokens_gate(st: &AppState) -> Option<Response> {
    if st.tools_enabled {
        None
    } else {
        Some(
            (
                StatusCode::FORBIDDEN,
                "token management is local-only (disabled under --lan)",
            )
                .into_response(),
        )
    }
}

async fn api_tokens_get(State(st): State<Arc<AppState>>) -> Response {
    if let Some(resp) = tokens_gate(&st) {
        return resp;
    }
    // Pick up tokens the CLI generated since the last request.
    live::maybe_reload_config(&st);
    let cache = st.config.lock().unwrap();
    axum::Json(tokens_json(&cache.file)).into_response()
}

#[derive(serde::Deserialize)]
struct TokenRequest {
    player: String,
}

/// Generates (or replaces — one token per player) and returns the token once,
/// exactly like `xaerotools tokens generate`. Same lock + read-merge-write as
/// the roots mutations so a concurrent CLI call is never clobbered.
async fn api_tokens_generate(
    State(st): State<Arc<AppState>>,
    axum::Json(req): axum::Json<TokenRequest>,
) -> Response {
    if let Some(resp) = tokens_gate(&st) {
        return resp;
    }
    let player = req.player.trim().to_string();
    // The same segment rule region ingest enforces, checked at mint time so a
    // token generated in the UI always works for map upload too.
    if !ingest::safe_segment(&player) {
        return (
            StatusCode::BAD_REQUEST,
            "player name must be a plain name (letters, digits, space, _-. and similar; max 128)",
        )
            .into_response();
    }
    let token;
    {
        let mut cache = st.config.lock().unwrap();
        let fallback = cache.file.clone();
        let saved = config::with_file_lock(&st.config_path, || {
            let mut fresh = config::load(&st.config_path).unwrap_or(fallback);
            let token = fresh.set_token(&player, now_ms());
            config::save(&st.config_path, &fresh)?;
            Ok::<_, String>((fresh, token, config::file_stamp(&st.config_path)))
        });
        let (fresh, stamp) = match saved {
            Ok((f, t, s)) => {
                token = t;
                (f, s)
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        };
        cache.stamp = stamp;
        cache.file = fresh;
    }
    let tokens = tokens_json(&st.config.lock().unwrap().file);
    axum::Json(serde_json::json!({
        "player": player,
        "token": token,
        "tokens": tokens,
    }))
    .into_response()
}

async fn api_tokens_revoke(
    State(st): State<Arc<AppState>>,
    axum::Json(req): axum::Json<TokenRequest>,
) -> Response {
    if let Some(resp) = tokens_gate(&st) {
        return resp;
    }
    let player = req.player.trim().to_string();
    let removed;
    {
        let mut cache = st.config.lock().unwrap();
        let fallback = cache.file.clone();
        let saved = config::with_file_lock(&st.config_path, || {
            let mut fresh = config::load(&st.config_path).unwrap_or(fallback);
            let removed = fresh.revoke_token(&player);
            if removed {
                config::save(&st.config_path, &fresh)?;
            }
            Ok::<_, String>((fresh, removed, config::file_stamp(&st.config_path)))
        });
        let (fresh, stamp) = match saved {
            Ok((f, r, s)) => {
                removed = r;
                (f, s)
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        };
        cache.stamp = stamp;
        cache.file = fresh;
    }
    if !removed {
        return (StatusCode::NOT_FOUND, "no token for that player").into_response();
    }
    axum::Json(tokens_json(&st.config.lock().unwrap().file)).into_response()
}

// ------------------------------------------------------------ live players --

#[derive(serde::Deserialize)]
struct PlayerRequest {
    player: String,
}

/// Removes a live player marker for every viewer — roster cleanup for test or
/// duplicated accounts. Purely in-memory: tokens, backups and uploads are
/// untouched, and the marker returns the moment that account reports again.
/// Local-only like token management: a viewer must not be able to hide a
/// friend's marker from everyone else.
async fn api_players_remove(
    State(st): State<Arc<AppState>>,
    axum::Json(req): axum::Json<PlayerRequest>,
) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "marker removal is local-only (disabled under --lan)",
        )
            .into_response();
    }
    if st.live.remove_player(req.player.trim()) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::NOT_FOUND, "no live marker for that player").into_response()
    }
}

#[derive(serde::Deserialize)]
struct FsListQuery {
    path: Option<String>,
}

/// Lists subdirectories for the root picker. Local-only: server-side folder
/// browsing stays disabled under --lan.
async fn api_fs_list(State(st): State<Arc<AppState>>, Query(q): Query<FsListQuery>) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "folder browsing is local-only (disabled under --lan)",
        )
            .into_response();
    }
    let path = q
        .path
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        // Windows sets USERPROFILE, not HOME.
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("/"));
    let path = canon(&path);
    let Ok(entries) = std::fs::read_dir(&path) else {
        return (StatusCode::BAD_REQUEST, "cannot read directory").into_response();
    };
    let mut dirs: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    // Dot-directories must be listed: the folder this browser exists to find
    // is `.minecraft` on every platform. They sort last so the noise of a
    // home directory's dotfiles stays out of the way.
    dirs.sort_by_key(|a| (a.starts_with('.'), a.to_lowercase()));
    axum::Json(serde_json::json!({
        "path": path.display().to_string(),
        "parent": path.parent().map(|p| p.display().to_string()),
        "dirs": dirs,
    }))
    .into_response()
}

mod auth {
    use std::collections::HashMap;
    use std::net::{IpAddr, SocketAddr};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use axum::extract::{ConnectInfo, Request, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::middleware::Next;
    use axum::response::{Html, IntoResponse, Redirect, Response};
    use axum::Form;
    use tokio::sync::Semaphore;

    /// Browsers cap a cookie at 400 days. The session itself lasts until the
    /// server restarts, so the cookie must not be what ends it.
    const SESSION_MAX_AGE: u32 = 34_560_000;
    /// Backoff steps: 300 ms per failed attempt, capped at 21 (6.3 s).
    const MAX_FAILURES: u32 = 21;
    /// How long an address's failure count outlives its last attempt. It is
    /// never dropped when a backoff ends: that would reset the count, and
    /// every guess would cost only the first step.
    const PEER_IDLE: Duration = Duration::from_secs(15 * 60);
    /// Addresses tracked at once. Past it, new addresses share one throttle,
    /// so a flood of addresses cannot grow the table without bound.
    const PEER_CAP: usize = 4096;

    pub struct Auth {
        password: String,
        token: String,
        /// Login throttle per client address; `None` is the shared slot for
        /// addresses past PEER_CAP.
        peers: Mutex<HashMap<Option<IpAddr>, Peer>>,
    }

    /// One password check at a time per address, each failure lengthening the
    /// wait: an address guessing only slows itself down, never everyone else.
    struct Peer {
        gate: Arc<Semaphore>,
        failures: u32,
        last: Instant,
    }

    impl Peer {
        fn new(now: Instant) -> Peer {
            Peer {
                gate: Arc::new(Semaphore::new(1)),
                failures: 0,
                last: now,
            }
        }
    }

    /// Equality that takes the same time for any two inputs up to 256 bytes,
    /// so neither a password nor a session token leaks its length or a
    /// matching prefix through timing.
    fn fixed_eq(a: &[u8], b: &[u8]) -> bool {
        let mut diff = a.len() ^ b.len();
        for i in 0..a.len().max(b.len()).max(256) {
            let x = a.get(i).copied().unwrap_or(0);
            let y = b.get(i).copied().unwrap_or(0);
            diff |= (x ^ y) as usize;
        }
        diff == 0
    }

    impl Auth {
        pub fn new(password: String) -> Auth {
            let mut raw = [0u8; 32];
            getrandom::fill(&mut raw).expect("os rng");
            let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
            Auth {
                password,
                token,
                peers: Mutex::new(HashMap::new()),
            }
        }

        fn check_password(&self, attempt: &str) -> bool {
            fixed_eq(attempt.as_bytes(), self.password.as_bytes())
        }

        /// The throttle slot and gate for an attempt from `ip`. Entries go only
        /// when idle for PEER_IDLE and nobody is queued on their gate.
        fn enter(&self, ip: IpAddr) -> (Option<IpAddr>, Arc<Semaphore>) {
            let now = Instant::now();
            let mut peers = self.peers.lock().unwrap();
            peers.retain(|_, p| {
                Arc::strong_count(&p.gate) > 1 || now.duration_since(p.last) < PEER_IDLE
            });
            let key = if peers.len() < PEER_CAP || peers.contains_key(&Some(ip)) {
                Some(ip)
            } else {
                None
            };
            let peer = peers.entry(key).or_insert_with(|| Peer::new(now));
            peer.last = now;
            (key, peer.gate.clone())
        }

        /// Counts a wrong password and returns how long its gate stays shut.
        fn fail(&self, key: Option<IpAddr>) -> Duration {
            let now = Instant::now();
            let mut peers = self.peers.lock().unwrap();
            let peer = peers.entry(key).or_insert_with(|| Peer::new(now));
            peer.failures = (peer.failures + 1).min(MAX_FAILURES);
            peer.last = now;
            Duration::from_millis(300 * peer.failures as u64)
        }

        /// Kept rather than removed: a fresh entry would bring a second gate
        /// while attempts are still queued on this one.
        fn succeed(&self, key: Option<IpAddr>) {
            if let Some(peer) = self.peers.lock().unwrap().get_mut(&key) {
                peer.failures = 0;
            }
        }
    }

    fn has_session(auth: &Auth, req: &Request) -> bool {
        req.headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .map(|cookies| {
                cookies.split(';').any(|c| {
                    c.trim()
                        .strip_prefix("xt_session=")
                        .is_some_and(|v| fixed_eq(v.as_bytes(), auth.token.as_bytes()))
                })
            })
            .unwrap_or(false)
    }

    pub async fn require_session(
        State(auth): State<Arc<Auth>>,
        req: Request,
        next: Next,
    ) -> Response {
        // Ingest authenticates with its own bearer tokens (ADR 007), never
        // the viewer session: exact routes only, and every other /ingest*
        // path 404s rather than falling through to the UI.
        if req.uri().path().starts_with("/ingest") {
            if req.method() == axum::http::Method::POST
                && matches!(
                    req.uri().path(),
                    "/ingest/v1/position"
                        | "/ingest/v1/region"
                        | "/ingest/v1/preview"
                        | "/ingest/v1/highlights"
                )
            {
                return next.run(req).await;
            }
            return StatusCode::NOT_FOUND.into_response();
        }
        if crate::cross_site_write(&req) {
            return (StatusCode::FORBIDDEN, "cross-origin request rejected").into_response();
        }
        if has_session(&auth, &req) {
            return next.run(req).await;
        }
        if req.uri().path().starts_with("/api")
            || req.uri().path().starts_with("/tiles")
            || req.uri().path().starts_with("/hl")
            || req.uri().path().starts_with("/atlas")
            || req.uri().path().starts_with("/preview")
            || req.uri().path().starts_with("/ws")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        Redirect::to(&login_path(req.uri().path())).into_response()
    }

    /// The login page relative to `path`, so a server a reverse proxy mounts
    /// below a path sends the browser to its own login, not the site's root.
    fn login_path(path: &str) -> String {
        "../".repeat(path.matches('/').count().saturating_sub(1)) + "login"
    }

    // The script carries the link's #view through the POST: the redirect
    // after it then lands on the view the link named, not the default one.
    pub async fn login_page() -> Html<&'static str> {
        Html(
            r#"<!doctype html><meta charset="utf-8"><title>XaeroTools login</title>
<style>body{background:#14161a;color:#d7dae0;font-family:system-ui;display:grid;place-items:center;height:100vh;margin:0}
form{background:#242833;padding:2em;border-radius:10px;display:flex;gap:10px;flex-direction:column;min-width:260px}
input,button{padding:9px;border-radius:6px;border:1px solid #2c313d;background:#14161a;color:#d7dae0;font:inherit}
button{background:#4f8ef7;color:#fff;border:none;cursor:pointer}</style>
<form method="post" action="login"><b>XaeroTools</b>
<input type="password" name="password" placeholder="password" autofocus>
<button>Open map</button></form>
<script>document.forms[0].action+=location.hash</script>"#,
        )
    }

    #[derive(serde::Deserialize)]
    pub struct LoginForm {
        password: String,
    }

    pub async fn login_submit(
        State(auth): State<Arc<Auth>>,
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        headers: HeaderMap,
        Form(form): Form<LoginForm>,
    ) -> Response {
        let (key, gate) = auth.enter(peer.ip().to_canonical());
        // Wait behind this address's earlier attempts, then check: parallel
        // guesses are answered one backoff after another.
        let permit = gate.acquire_owned().await;
        if !auth.check_password(&form.password) {
            let delay = auth.fail(key);
            // Detached: a client that hangs up drops this handler, and must
            // not free the gate before its backoff is over.
            let _ = tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                drop(permit);
            })
            .await;
            return (
                StatusCode::UNAUTHORIZED,
                Html(
                    "wrong password — <a href='login' onclick='this.href+=location.hash' \
                     style='color:#4f8ef7'>retry</a>",
                ),
            )
                .into_response();
        }
        auth.succeed(key);
        // Behind a TLS proxy the cookie must never go out over plain http.
        // The header can only add a restriction, so it is taken as sent.
        let secure = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .is_some_and(|proto| proto.trim().eq_ignore_ascii_case("https"));
        (
            [(
                header::SET_COOKIE,
                format!(
                    "xt_session={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={SESSION_MAX_AGE}{}",
                    auth.token,
                    if secure { "; Secure" } else { "" }
                ),
            )],
            Redirect::to("."),
        )
            .into_response()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn attempt(
            auth: &Arc<Auth>,
            ip: [u8; 4],
            password: &str,
            headers: HeaderMap,
        ) -> impl std::future::Future<Output = Response> + Send + 'static {
            login_submit(
                State(auth.clone()),
                ConnectInfo(SocketAddr::from((ip, 50000))),
                headers,
                Form(LoginForm {
                    password: password.into(),
                }),
            )
        }

        async fn timed(fut: impl std::future::Future<Output = Response>) -> (StatusCode, Duration) {
            let start = Instant::now();
            let resp = fut.await;
            (resp.status(), start.elapsed())
        }

        const A: [u8; 4] = [192, 168, 1, 7];
        const B: [u8; 4] = [192, 168, 1, 8];

        #[tokio::test]
        async fn one_address_guessing_does_not_hold_up_another() {
            let auth = Arc::new(Auth::new("secret".into()));
            let guess = tokio::spawn(attempt(&auth, A, "wrong", HeaderMap::new()));
            tokio::time::sleep(Duration::from_millis(20)).await;
            let (status, took) = timed(attempt(&auth, B, "secret", HeaderMap::new())).await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            assert!(took < Duration::from_millis(150), "{took:?}");
            assert_eq!(guess.await.unwrap().status(), StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn hanging_up_does_not_end_the_backoff() {
            let auth = Arc::new(Auth::new("secret".into()));
            let start = Instant::now();
            let guess = tokio::spawn(attempt(&auth, A, "wrong", HeaderMap::new()));
            tokio::time::sleep(Duration::from_millis(30)).await;
            // What hyper does with the handler when the client disconnects.
            guess.abort();
            let (status, _) = timed(attempt(&auth, A, "secret", HeaderMap::new())).await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            assert!(start.elapsed() >= Duration::from_millis(290));
        }

        #[tokio::test]
        async fn each_failure_waits_longer_than_the_last() {
            let auth = Arc::new(Auth::new("secret".into()));
            let (status, first) = timed(attempt(&auth, A, "wrong", HeaderMap::new())).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert!(first >= Duration::from_millis(290), "{first:?}");
            // The count must survive the end of the first backoff.
            let (_, second) = timed(attempt(&auth, A, "wrong", HeaderMap::new())).await;
            assert!(second >= Duration::from_millis(590), "{second:?}");
        }

        #[tokio::test]
        async fn the_session_cookie_outlives_a_week_and_is_secure_behind_tls() {
            let auth = Arc::new(Auth::new("secret".into()));
            let resp = attempt(&auth, A, "secret", HeaderMap::new()).await;
            assert_eq!(resp.headers()[header::LOCATION], ".");
            let cookie = resp.headers()[header::SET_COOKIE].to_str().unwrap();
            assert!(cookie.contains("Max-Age=34560000"), "{cookie}");
            assert!(!cookie.contains("Secure"), "{cookie}");
            let mut proxied = HeaderMap::new();
            proxied.insert("x-forwarded-proto", "https".parse().unwrap());
            let resp = attempt(&auth, A, "secret", proxied).await;
            let cookie = resp.headers()[header::SET_COOKIE].to_str().unwrap();
            assert!(cookie.ends_with("; Secure"), "{cookie}");
        }

        #[test]
        fn the_login_redirect_stays_below_a_proxy_mount() {
            assert_eq!(login_path("/"), "login");
            assert_eq!(login_path("/assets"), "login");
            assert_eq!(login_path("/assets/index.js"), "../login");
            assert_eq!(login_path("/a/b/"), "../../login");
        }
    }
}

// ---------------------------------------------------------------------- UI --

async fn ui_index(headers: header::HeaderMap) -> Response {
    serve_ui("index.html", &headers)
}

async fn ui_asset(headers: header::HeaderMap, AxPath(path): AxPath<String>) -> Response {
    if path.starts_with("api/")
        || path.starts_with("tiles/")
        || path.starts_with("ingest/")
        || path.starts_with("ws/")
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    serve_ui(&path, &headers)
}

fn serve_ui(path: &str, headers: &header::HeaderMap) -> Response {
    // Live-dev override: serve from a directory instead of the embedded
    // build. Reads from disk, so it gets the same segment filter as
    // atlas_asset — no traversal, no absolute components.
    if let Some(dir) = std::env::var_os("XT_WEBUI_DIR") {
        if path.split('/').any(|seg| {
            seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') || seg.contains(':')
        }) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let full = PathBuf::from(dir).join(path);
        if let Ok(bytes) = std::fs::read(&full) {
            return ([(header::CONTENT_TYPE, guess_mime(path))], bytes).into_response();
        }
    }
    match WEBUI.get_file(path) {
        Some(f) => {
            // Vite content-hashes every file name under assets/, so such a
            // name never changes meaning. index.html names the current ones,
            // so the browser revalidates it on every load.
            let cache = if path.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            let etag = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                f.contents().hash(&mut h);
                format!("\"ui.{:x}\"", h.finish())
            };
            let inm: Option<String> = headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            if inm_matches(&inm, &etag) {
                return (
                    StatusCode::NOT_MODIFIED,
                    [
                        (header::CACHE_CONTROL, cache.to_string()),
                        (header::ETAG, etag),
                    ],
                )
                    .into_response();
            }
            (
                [
                    (header::CONTENT_TYPE, guess_mime(path).to_string()),
                    (header::CACHE_CONTROL, cache.to_string()),
                    (header::ETAG, etag),
                ],
                f.contents(),
            )
                .into_response()
        }
        None if path != "index.html" => serve_ui("index.html", headers), // SPA fallback
        None => (StatusCode::NOT_FOUND, "webui not built").into_response(),
    }
}

fn guess_mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript",
        "css" => "text/css",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "json" => "application/json",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

// --------------------------------------------------------------------- API --

#[derive(Serialize)]
struct StateJson {
    worlds: Vec<WorldJson>,
    /// Locally mirrored Atlas tile pyramids (empty = mirror absent).
    atlas: Vec<AtlasSet>,
    /// Merge tools are local-only; false under --lan.
    #[serde(rename = "toolsEnabled")]
    tools_enabled: bool,
    /// Cache occupancy, so a slow map can be diagnosed without a profiler.
    caches: CacheStatsJson,
    /// Root of the local Atlas mirror behind `/atlas/`, if one is configured.
    #[serde(rename = "atlasDir")]
    atlas_dir: Option<String>,
    /// Where region uploads land (per-player backups + merged tree). Null for
    /// a password-mode viewer, like every other host path.
    #[serde(rename = "ingestDir")]
    ingest_dir: Option<String>,
    /// True when the server listens on every interface (`--lan`), so other
    /// machines can reach it; false means this computer only.
    lan: bool,
    /// `http://<this machine's network address>:<port>` under `--lan`, for
    /// the host's own browser on loopback, whose page address is no use to a
    /// friend. Null for everyone else, and when no address is found.
    #[serde(rename = "lanUrl")]
    lan_url: Option<String>,
    /// The overlay palette, in match order (first `pattern` a DB file name
    /// contains wins). The viewer needs it for each overlay's label, its
    /// description and its default colour; it used to keep its own copy,
    /// which drifted from what the server actually painted.
    #[serde(rename = "hlPalette")]
    hl_palette: Vec<HlPaletteJson>,
}

#[derive(Serialize)]
struct HlPaletteJson {
    /// Substring matched against the DB file name.
    pattern: &'static str,
    label: &'static str,
    detection: &'static str,
    /// `#rrggbb` — what the server paints when the tile URL carries no `c=`.
    color: String,
    /// False only for LavaColumns, whose value column is a column height: its
    /// rows fade by height instead of drawing a flat highlight.
    #[serde(rename = "isTimestamp")]
    is_timestamp: bool,
    /// True when a companion client can stream this module's finds live
    /// (`POST /ingest/v1/highlights`).
    syncable: bool,
}

fn hl_palette_json() -> Vec<HlPaletteJson> {
    xaero_db::HL_PALETTE
        .iter()
        .map(|i| HlPaletteJson {
            pattern: i.pattern,
            label: i.label,
            detection: i.detection,
            color: format!("#{:02x}{:02x}{:02x}", i.color[0], i.color[1], i.color[2]),
            is_timestamp: !i.semantics.prefers_max(),
            syncable: highlights::SYNCABLE
                .iter()
                .any(|db| xaero_db::highlight_db_info(db).map(|e| e.pattern) == Some(i.pattern)),
        })
        .collect()
}

#[derive(serde::Serialize)]
struct CacheStatsJson {
    #[serde(rename = "tileEntries")]
    tile_entries: usize,
    #[serde(rename = "tileBytes")]
    tile_bytes: usize,
    /// Region thumbnails held for the zoomed-out pyramid. A high count here is
    /// why a zoomed-out view that was slow once is fast afterwards.
    #[serde(rename = "thumbEntries")]
    thumb_entries: usize,
    #[serde(rename = "thumbBytes")]
    thumb_bytes: usize,
    #[serde(rename = "indexedMaps")]
    indexed_maps: usize,
}

/// One Atlas point of interest, exactly the fields the viewer draws.
///
/// Re-parsed server-side rather than stored as opaque JSON so a client cannot
/// turn this endpoint into arbitrary persisted content.
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct AtlasLocation {
    name: String,
    description: String,
    tags: Option<String>,
    dimension: i32,
    x: f64,
    y: f64,
    z: f64,
    wiki: Option<String>,
    #[serde(rename = "videoUrl")]
    video_url: Option<String>,
    #[serde(rename = "dateAddedUtc")]
    date_added_utc: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct AtlasStore {
    #[serde(rename = "fetchedMs")]
    fetched_ms: u64,
    locations: Vec<AtlasLocation>,
}

/// Cap on an uploaded POI payload. The real list is ~311 KB.
const ATLAS_STORE_MAX: usize = 2 << 20;

fn atlas_store_path(st: &AppState) -> PathBuf {
    st.config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("atlas-locations.json")
}

/// Returns the stored Atlas POI list.
///
/// The server never contacts the Atlas API itself and never expires this:
/// the whole point is that the data is downloaded once, by the user, and then
/// served locally forever. Refreshing is an explicit action in the UI.
async fn api_atlas_locations_get(State(st): State<Arc<AppState>>) -> Response {
    let path = atlas_store_path(&st);
    let Ok(text) = tokio::fs::read_to_string(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match serde_json::from_str::<AtlasStore>(&text) {
        Ok(store) => axum::Json(serde_json::json!({
            "fetchedMs": store.fetched_ms,
            "count": store.locations.len(),
            "locations": store.locations,
        }))
        .into_response(),
        Err(e) => {
            eprintln!("atlas: bad {}: {e}", path.display());
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// Stores a POI list the browser downloaded, so no later session needs to.
async fn api_atlas_locations_put(
    State(st): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> Response {
    if !st.tools_enabled {
        return (
            StatusCode::FORBIDDEN,
            "atlas storage is local-only (disabled under --lan)",
        )
            .into_response();
    }
    if body.len() > ATLAS_STORE_MAX {
        return (StatusCode::PAYLOAD_TOO_LARGE, "atlas payload too large").into_response();
    }
    let locations: Vec<AtlasLocation> = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, format!("bad atlas payload: {e}")).into_response()
        }
    };
    let store = AtlasStore {
        fetched_ms: now_ms(),
        locations,
    };
    let path = atlas_store_path(&st);
    let text = match serde_json::to_string(&store) {
        Ok(t) => t,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    match config::save_sidecar(&path, &text) {
        Ok(()) => (
            StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, "no-store")],
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// Serves a file from the local Atlas mirror. Only plain, relative path
/// segments are accepted — no parent traversal, no absolute components.
async fn atlas_asset(State(st): State<Arc<AppState>>, AxPath(path): AxPath<String>) -> Response {
    let Some(root) = &st.atlas_dir else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if path.split('/').any(|seg| {
        seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') || seg.contains(':')
    }) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let file = root.join(&path);
    let Ok(bytes) = tokio::fs::read(&file).await else {
        // Atlas pyramids are sparse, so misses are normal and endless. Let the
        // browser remember them briefly; without this the same absent tiles are
        // re-requested on every reload.
        return (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "public, max-age=300")],
        )
            .into_response();
    };
    let mime = match file.extension().and_then(|e| e.to_str()) {
        Some("png") => "image/png",
        Some("json") => "application/json",
        Some("xml") => "text/xml",
        _ => "application/octet-stream",
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            // The mirror is immutable in practice; let the browser keep tiles.
            (header::CACHE_CONTROL, "public, max-age=604800"),
        ],
        bytes,
    )
        .into_response()
}

#[derive(Serialize)]
struct WorldJson {
    id: String,
    root: String,
    /// The world's world-map folder on disk (tools tab path pickers).
    #[serde(rename = "mapPath")]
    map_path: Option<String>,
    /// "user" root, or an ingest-managed tree: "ingestMerged" (the shared
    /// upload map) / "ingestPlayer" (one uploader's verbatim backup, `player`
    /// set). Lets the UI label duplicate world ids and find the merged tree
    /// to overlay on the world being viewed.
    origin: &'static str,
    player: Option<String>,
    dims: Vec<DimJson>,
    databases: Vec<String>,
    #[serde(rename = "hasWaypoints")]
    has_waypoints: bool,
}

#[derive(Serialize)]
struct DimJson {
    folder: String,
    /// "overworld" | "the_nether" | "the_end" | full custom id | null.
    /// A behaviour hint (Nether scaling, cave defaults), NOT an identity: five
    /// different custom dimensions all report "overworld" here.
    #[serde(rename = "dimType")]
    dim_type: Option<String>,
    /// Decoded resource key, e.g. "minecraft:worlds/2b2t/2b2t_1".
    #[serde(rename = "dimId")]
    dim_id: Option<String>,
    /// Human-readable name for the dimension picker. This is what keeps six
    /// custom dimensions from all rendering as "Overworld".
    label: String,
    mws: Vec<MwJson>,
}

#[derive(Serialize)]
struct MwJson {
    id: String,
    display: String,
    #[serde(rename = "caveLayers")]
    cave_layers: Vec<i32>,
    /// Display name per entry of `cave_layers`, same order. The sentinel layer
    /// is "Cave (full column)", not "Cave layer -2147483648".
    #[serde(rename = "caveLabels")]
    cave_labels: Vec<String>,
}

fn dim_type_string(d: &Dimension) -> String {
    match d {
        Dimension::Overworld => "overworld".into(),
        Dimension::Nether => "the_nether".into(),
        Dimension::End => "the_end".into(),
        Dimension::Custom(id) => id.clone(),
    }
}

async fn api_state(
    State(st): State<Arc<AppState>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    let lan = st.listen.ip().is_unspecified();
    let lan_url = (lan && peer.ip().to_canonical().is_loopback())
        .then(lan_ip)
        .flatten()
        .map(|ip| format!("http://{}", SocketAddr::new(ip, st.listen.port())));
    let caches = {
        let (tile_entries, tile_bytes) = {
            let t = st.tiles.lock().unwrap();
            (t.len(), t.bytes())
        };
        let (thumb_entries, thumb_bytes) = {
            let t = st.thumbs.lock().unwrap();
            (t.len(), t.bytes())
        };
        CacheStatsJson {
            tile_entries,
            tile_bytes,
            thumb_entries,
            thumb_bytes,
            indexed_maps: st.indexes.read().unwrap().len(),
        }
    };
    let snapshot = st.worlds.read().unwrap().clone();
    let merged_root = canon(&st.ingest_dir.join("merged"));
    let players_root = canon(&st.ingest_dir.join("players"));
    let worlds = snapshot
        .iter()
        .map(|we| {
            let (origin, player) = if we.root == merged_root {
                ("ingestMerged", None)
            } else if we.root.parent() == Some(players_root.as_path()) {
                (
                    "ingestPlayer",
                    we.root.file_name().map(|s| s.to_string_lossy().to_string()),
                )
            } else {
                ("user", None)
            };
            WorldJson {
                id: we.world.id.clone(),
                root: public_root(&st, &we.root),
                map_path: we
                    .world
                    .world_map_path
                    .as_ref()
                    .filter(|_| st.tools_enabled)
                    .map(|p| p.display().to_string()),
                origin,
                player,
                dims: we
                    .world
                    .dims
                    .iter()
                    .map(|d| DimJson {
                        folder: d.folder.clone(),
                        dim_type: d.dimension_type().as_ref().map(dim_type_string),
                        dim_id: d.dimension_id(),
                        label: d.label(),
                        mws: d
                            .multiworlds
                            .iter()
                            .map(|m| MwJson {
                                id: m.id.clone(),
                                display: m.display.clone(),
                                cave_labels: m
                                    .cave_layers
                                    .iter()
                                    .map(|n| xaero_core::naming::cave_layer_label(*n))
                                    .collect(),
                                cave_layers: m.cave_layers.clone(),
                            })
                            .collect(),
                    })
                    .collect(),
                databases: we.world.databases.clone(),
                has_waypoints: !we.world.waypoint_files.is_empty(),
            }
        })
        .collect();
    axum::Json(StateJson {
        worlds,
        atlas: st.atlas_sets.clone(),
        tools_enabled: st.tools_enabled,
        caches,
        atlas_dir: st
            .atlas_dir
            .as_ref()
            .filter(|_| st.tools_enabled)
            .map(|p| p.display().to_string()),
        ingest_dir: st
            .tools_enabled
            .then(|| st.ingest_dir.display().to_string()),
        lan,
        lan_url,
        hl_palette: hl_palette_json(),
    })
}

/// The address this machine reaches the rest of the network from. Connecting
/// a UDP socket sends nothing: the OS only picks a route and a source address
/// for it, so this is no network call. 192.0.2.1 is a documentation address
/// no host has, reached through the default route.
pub fn lan_ip() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.connect(("192.0.2.1", 9)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// A root as the viewer may see it. The local user gets the path; a
/// password-mode viewer gets a key that is stable for this run and still ends
/// in the folder's name, because the viewer labels same-named worlds by it and
/// tells world entries apart by it across rescans. A bare folder name would
/// not do: two instances' `.minecraft` folders would collide.
fn public_root(st: &AppState, root: &Path) -> String {
    use std::hash::BuildHasher;
    if st.tools_enabled {
        return root.display().to_string();
    }
    let name = root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{:016x}/{name}", st.path_key.hash_one(root))
}

/// A file in one of `worlds` as the viewer may see it: the path for the
/// local user, otherwise relative to its root behind `public_root`. A bare
/// file name would locate nothing (`0_0.zip` exists in every dimension).
fn public_path(st: &AppState, worlds: &[WorldEntry], path: &Path) -> String {
    if st.tools_enabled {
        return path.display().to_string();
    }
    let inside = worlds
        .iter()
        .filter_map(|we| Some((&we.root, path.strip_prefix(&we.root).ok()?)))
        .max_by_key(|(root, _)| root.as_os_str().len());
    match inside {
        // Joined by hand: `rel.display()` would mix a Windows host's `\` into
        // a key that is otherwise `/`-separated.
        Some((root, rel)) => rel.iter().fold(public_root(st, root), |key, part| {
            format!("{key}/{}", part.to_string_lossy())
        }),
        None => path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

#[derive(Serialize)]
struct WaypointFileJson {
    #[serde(rename = "dimFolder")]
    dim_folder: String,
    #[serde(rename = "dimKey")]
    dim_key: Option<String>,
    file: String,
    waypoints: Vec<WaypointJson>,
}

#[derive(Serialize)]
struct WaypointJson {
    name: String,
    initials: String,
    x: i32,
    y: Option<i32>,
    z: i32,
    color: u8,
    rgb: String,
    disabled: bool,
    purpose: i32,
    set: String,
    /// True when this waypoint no longer exists in any live game file and is
    /// preserved only by the vault.
    archived: bool,
}

async fn api_waypoints(State(st): State<Arc<AppState>>, AxPath(w): AxPath<usize>) -> Response {
    let worlds = st.worlds.read().unwrap().clone();
    let Some(we) = worlds.get(w) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut files = Vec::new();
    for (dim_folder, path) in &we.world.waypoint_files {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let parsed = parse_waypoints_file(&String::from_utf8_lossy(&bytes));
        let dim_key = Dimension::from_minimap_folder(dim_folder).map(|d| d.resource_key());
        files.push(WaypointFileJson {
            dim_folder: dim_folder.clone(),
            dim_key,
            file: path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            waypoints: parsed
                .waypoints
                .into_iter()
                .map(|wp| {
                    let [r, g, b] = waypoint_color_rgb(wp.color);
                    WaypointJson {
                        rgb: format!("#{r:02x}{g:02x}{b:02x}"),
                        name: wp.name,
                        initials: wp.initials,
                        x: wp.x,
                        y: wp.y,
                        z: wp.z,
                        color: wp.color,
                        disabled: wp.disabled,
                        purpose: wp.purpose,
                        set: wp.set,
                        archived: false,
                    }
                })
                .collect(),
        });
    }

    // Vault-only (archived) waypoints: rows the game files no longer contain.
    if let Some(vault) = &st.vault {
        let archived = vault
            .lock()
            .unwrap()
            .waypoints_for_world(&we.world.id, true)
            .unwrap_or_default();
        if !archived.is_empty() {
            // Group per dimension so the client can filter like live files.
            let mut by_dim: HashMap<String, Vec<WaypointJson>> = HashMap::new();
            for wp in archived {
                let [r, g, b] = waypoint_color_rgb(wp.color);
                by_dim
                    .entry(wp.dim_key.clone())
                    .or_default()
                    .push(WaypointJson {
                        rgb: format!("#{r:02x}{g:02x}{b:02x}"),
                        name: wp.name,
                        initials: wp.initials,
                        x: wp.x,
                        y: wp.y,
                        z: wp.z,
                        color: wp.color,
                        disabled: false,
                        purpose: wp.purpose,
                        set: wp.set,
                        archived: true,
                    });
            }
            for (dim_key, waypoints) in by_dim {
                files.push(WaypointFileJson {
                    dim_folder: "vault".into(),
                    dim_key: Some(dim_key),
                    file: "vault".into(),
                    waypoints,
                });
            }
        }
    }
    axum::Json(files).into_response()
}

#[derive(Serialize)]
struct VaultSyncResponse {
    report: xaero_db::vault::VaultSyncReport,
}

async fn api_vault_sync(State(st): State<Arc<AppState>>) -> Response {
    let Some(vault) = st.vault.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "vault unavailable").into_response();
    };
    let worlds = st.worlds.read().unwrap().clone();
    let result = tokio::task::spawn_blocking(move || vault_sync_now(&vault, &worlds))
        .await
        .unwrap_or(Err("sync task failed".into()));
    match result {
        Ok(report) => axum::Json(VaultSyncResponse { report }).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

async fn api_refresh(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    // Epoch first, so watcher batches classified before the clear drop
    // themselves instead of resurrecting a stale index.
    st.epoch.fetch_add(1, Ordering::SeqCst);
    st.indexes.write().unwrap().clear();
    st.tiles.lock().unwrap().clear();
    st.stale_stamps.lock().unwrap().clear();
    st.generation.fetch_add(1, Ordering::Relaxed);
    StatusCode::NO_CONTENT
}

// ------------------------------------------------------------------- tiles --

fn parse_layer(layer: &str) -> Option<Option<i32>> {
    if layer == "surface" {
        return Some(None);
    }
    layer.strip_prefix("cave-")?.parse().ok().map(Some)
}

/// Query of a tile request. `v` is the live updater's cache-buster and is
/// deliberately ignored here; `roof` selects the see-through-roof view.
#[derive(serde::Deserialize)]
struct TileQuery {
    #[serde(default)]
    roof: Option<String>,
}

/// `roof=<obsidian>,<snow>`, each 0..=255. Anything else is ignored rather
/// than refused: a tile request is not the place to argue about a query.
fn parse_roof(q: &TileQuery) -> Option<(u8, u8)> {
    let raw = q.roof.as_deref()?;
    let (o, s) = raw.split_once(',')?;
    Some((o.trim().parse().ok()?, s.trim().parse().ok()?))
}

async fn tile(
    State(st): State<Arc<AppState>>,
    headers: header::HeaderMap,
    Query(q): Query<TileQuery>,
    AxPath((w, d, m, layer, z, x, y)): AxPath<(usize, usize, usize, String, i32, i32, i32)>,
) -> Response {
    let Some(cave) = parse_layer(&layer) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let map = MapId {
        world: w,
        dim: d,
        mw: m,
        cave,
        roof: parse_roof(&q),
    };
    if !(-16..=0).contains(&z) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Tiles are hundreds of KB and a pan re-requests most of the screen, so
    // revalidation matters: the cache stamp (a region's mtime, or the map
    // generation for composed tiles) is exactly the identity of the bytes,
    // and a matching If-None-Match answers 304 *before* any rendering.
    let inm: Option<String> = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let tools = st.tools_enabled;
    let result = tokio::task::spawn_blocking(move || tile_blocking(&st, map, z, x, y, inm))
        .await
        .unwrap_or(Err("render task failed".into()));
    match result {
        Ok(TileResp::NotModified(etag)) => {
            (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response()
        }
        Ok(TileResp::Full(tile, etag)) => {
            let body = match tile {
                Some(png) => png.as_ref().clone(),
                // A real transparent PNG, not 204: browsers render bodyless
                // image responses as garbage/broken tiles.
                None => empty_tile_png().to_vec(),
            };
            (
                [
                    (header::CONTENT_TYPE, "image/png".to_string()),
                    (header::CACHE_CONTROL, "no-cache".to_string()),
                    (header::ETAG, etag),
                ],
                body,
            )
                .into_response()
        }
        Err(e) => tile_failed(tools, e),
    }
}

/// A tile that failed on the server. The error names host paths, which a
/// password-protected server keeps from its visitors (as `public_path` does
/// for the API): there it goes to the log, and the body only says so.
fn tile_failed(tools_enabled: bool, e: String) -> Response {
    if tools_enabled {
        return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
    }
    eprintln!("tile: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, "tile failed").into_response()
}

/// What `tile_blocking` answers: a body with its ETag, or just the ETag when
/// the client's If-None-Match already matches (no render happened).
enum TileResp {
    NotModified(String),
    Full(EncodedTile, String),
}

/// The browser-facing tile identity. Besides the coordinates and content
/// stamp it carries the layer directory's hash: MapIds are positional, so
/// after a roots change the same URL can point at a different world — an
/// mtime collision must not let a stale browser entry revalidate. The renderer
/// version closes it: content stamps are file mtimes, the same across
/// releases, so a release that draws differently must not get a 304.
fn tile_etag(dir_hash: u64, z: i32, x: i32, y: i32, stamp: u64) -> String {
    format!(
        "\"{z}.{x}.{y}.{stamp}.{dir_hash:x}.{}\"",
        pyramid::RENDER_ALGO_VERSION
    )
}

/// If-None-Match takes the weak comparison (RFC 9110 13.1.2): a proxy that
/// marks a validator `W/` still names the same bytes.
fn inm_matches(inm: &Option<String>, etag: &str) -> bool {
    inm.as_deref().is_some_and(|v| {
        v.split(',').any(|c| {
            let c = c.trim();
            c.strip_prefix("W/").unwrap_or(c) == etag
        })
    })
}

fn hash_path(p: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

/// Full-size fully transparent tile, encoded once. Full-size (not a stretched
/// 1x1) so browsers never draw scaling/outline artifacts for empty areas.
fn empty_tile_png() -> &'static [u8] {
    static PNG: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PNG.get_or_init(|| {
        encode_png(
            &vec![0u8; TILE * TILE * 4],
            png::DeflateCompression::Level(3),
        )
        .expect("empty tile")
    })
}

type IndexHandle = (
    Arc<RegionIndex>,
    u64,
    Arc<HashMap<(i32, i32), Vec<(i32, i32)>>>,
);

/// A region-index build in progress; later requests for the same map wait on
/// it instead of scanning the same million-file folder in parallel.
struct IndexSlot {
    done: Mutex<bool>,
    ready: std::sync::Condvar,
}

/// The key a map's region index is cached under. The index is a listing of
/// the layer folder, which the see-through-roof view shares with the plain
/// one, and live invalidation only ever names the roofless id.
fn index_key(map: &MapId) -> MapId {
    MapId {
        roof: None,
        ..map.clone()
    }
}

fn get_index(st: &AppState, map: &MapId) -> Result<IndexHandle, String> {
    let map = &index_key(map);
    loop {
        if let Some(cache) = st.indexes.read().unwrap().get(map) {
            return Ok((cache.index.clone(), cache.gen, cache.buckets.clone()));
        }
        let waiter = {
            let mut infl = st.index_inflight.lock().unwrap();
            match infl.get(map) {
                Some(slot) => Some(slot.clone()),
                None => {
                    infl.insert(
                        map.clone(),
                        Arc::new(IndexSlot {
                            done: Mutex::new(false),
                            ready: std::sync::Condvar::new(),
                        }),
                    );
                    None
                }
            }
        };
        match waiter {
            Some(slot) => {
                // Follower: wait for the leader, then re-check the cache. If
                // the leader failed, the loop makes this request the next
                // leader and the error (if persistent) surfaces here too.
                let mut done = slot.done.lock().unwrap();
                while !*done {
                    done = slot.ready.wait(done).unwrap();
                }
                continue;
            }
            None => {
                // Leader. The guard releases waiters even if the build panics.
                struct Release<'a> {
                    st: &'a AppState,
                    map: &'a MapId,
                }
                impl Drop for Release<'_> {
                    fn drop(&mut self) {
                        if let Some(slot) = self.st.index_inflight.lock().unwrap().remove(self.map)
                        {
                            *slot.done.lock().unwrap() = true;
                            slot.ready.notify_all();
                        }
                    }
                }
                let _release = Release { st, map };
                return build_index(st, map);
            }
        }
    }
}

fn build_index(st: &AppState, map: &MapId) -> Result<IndexHandle, String> {
    let worlds = st.worlds.read().unwrap().clone();
    let we = worlds.get(map.world).ok_or("no such world")?;
    let dim = we.world.dims.get(map.dim).ok_or("no such dimension")?;
    let mw = dim.multiworlds.get(map.mw).ok_or("no such multiworld")?;
    let wm = we
        .world
        .world_map_path
        .as_ref()
        .ok_or("world has no map data")?;
    let build_start = std::time::Instant::now();
    let dir = layer_dir(wm, &dim.folder, &mw.id, map.cave);
    let idx = index_regions(&dir).map_err(|e| format!("index {}: {e}", dir.display()))?;
    let index = Arc::new(idx);
    let gen = st.generation.fetch_add(1, Ordering::Relaxed) + 1;
    // Insert BEFORE replaying the recent-changes ring: from here on a
    // concurrent batch either sees this map in `indexes` (and applies its
    // changes there itself), or pushed its ring entries before the read
    // below — either way nothing raced past both.
    let buckets = Arc::new(build_buckets(&index));
    {
        // A rescan may have re-dealt this positional id while the folder was
        // listed. Checked against the installed list with it read-locked, so
        // a rescan has either swapped already (and the id must still name
        // this folder) or swaps after the insert, and then the id keeps its
        // folder or every index is cleared.
        let installed = st.worlds.read().unwrap();
        if live::map_dir(&installed, map).as_deref() != Some(dir.as_path()) {
            return Ok((index, gen, buckets));
        }
        st.indexes.write().unwrap().insert(
            map.clone(),
            MapCache {
                index: index.clone(),
                gen,
                buckets: buckets.clone(),
                built: std::time::Instant::now(),
            },
        );
    }
    let replay: Vec<(i32, i32)> = {
        let ring = st.recent.lock().unwrap();
        ring.iter()
            .filter(|(m, _, _, t)| m == map && *t >= build_start)
            .map(|(_, rx, rz, _)| (*rx, *rz))
            .collect()
    };
    if replay.is_empty() {
        return Ok((index, gen, buckets));
    }
    Ok(replay_changes(st, map, index, gen, &replay))
}

/// Brings the just-installed index `base` up to date with the regions in
/// `replay`, which changed while it was being listed.
fn replay_changes(
    st: &AppState,
    map: &MapId,
    mut base: Arc<RegionIndex>,
    gen: u64,
    replay: &[(i32, i32)],
) -> IndexHandle {
    loop {
        let mut fixed = (*base).clone();
        for &(rx, rz) in replay {
            match live::stat_region(&base.dir, rx, rz) {
                Some(meta) => {
                    fixed.entries.insert((rx, rz), meta);
                }
                None => {
                    fixed.entries.remove(&(rx, rz));
                }
            }
        }
        let fixed = Arc::new(fixed);
        let buckets = Arc::new(build_buckets(&fixed));
        let mut indexes = st.indexes.write().unwrap();
        // After a rescan cleared it, the id may hold another folder's index
        // by now, or none.
        let Some(cache) = indexes.get_mut(map).filter(|c| c.index.dir == base.dir) else {
            return (fixed, gen, buckets);
        };
        // A live batch put changes of its own in meanwhile. Written over,
        // they would be missing until those regions change again.
        if !Arc::ptr_eq(&cache.index, &base) {
            base = cache.index.clone();
            continue;
        }
        cache.index = fixed.clone();
        cache.buckets = buckets.clone();
        return (fixed, gen, buckets);
    }
}

fn tile_blocking(
    st: &Arc<AppState>,
    map: MapId,
    z: i32,
    x: i32,
    y: i32,
    inm: Option<String>,
) -> Result<TileResp, String> {
    // A native tile is one region, and its filename is derivable from the tile
    // coordinates, so it does not need the region index at all. Building that
    // index means stat()ing every file in the folder — 1M+ on a real 2b2t
    // archive, tens of seconds — which used to be charged to the very first
    // tile the viewer asked for. Serve the pixels now and let the index build
    // when something actually needs it.
    if z == 0 {
        let indexed = st
            .indexes
            .read()
            .unwrap()
            .get(&index_key(&map))
            .map(|c| c.index.clone());
        let (dir, meta) = match &indexed {
            Some(index) => match index.entries.get(&(x, y)) {
                None => {
                    let etag = tile_etag(hash_path(&index.dir), z, x, y, 0);
                    if inm_matches(&inm, &etag) {
                        return Ok(TileResp::NotModified(etag));
                    }
                    return Ok(TileResp::Full(None, etag));
                }
                Some(meta) => (index.dir.clone(), *meta),
            },
            None => {
                let dir = layer_dir_for(st, &map)?;
                match live::stat_region(&dir, x, y) {
                    None => {
                        let etag = tile_etag(hash_path(&dir), z, x, y, 0);
                        if inm_matches(&inm, &etag) {
                            return Ok(TileResp::NotModified(etag));
                        }
                        return Ok(TileResp::Full(None, etag));
                    }
                    Some(meta) => (dir, meta),
                }
            }
        };
        let etag = tile_etag(hash_path(&dir), z, x, y, meta.mtime_ms);
        if inm_matches(&inm, &etag) {
            return Ok(TileResp::NotModified(etag));
        }
        let key = TileKey {
            map: map.clone(),
            db: None,
            tint: 0, // not a highlight tile
            z,
            x,
            y,
            stamp: meta.mtime_ms,
        };
        if let Some(hit) = st.tiles.lock().unwrap().get(&key) {
            return Ok(TileResp::Full(hit.clone(), etag));
        }
        let path = dir.join(format!(
            "{x}_{y}.{}",
            if meta.is_zip { "zip" } else { "xaero" }
        ));
        return single_flight(st, &key, || {
            // Another request may have finished this tile while we queued.
            if let Some(hit) = st.tiles.lock().unwrap().get(&key) {
                return Ok((hit.clone(), meta.mtime_ms));
            }
            let encoded = {
                let _permit = st.native_renders.enter();
                // Rendered once per region version and then cached and
                // re-sent to every viewer, so the slower, much smaller
                // deflate pays for itself.
                match render_native(st, &map, &path)? {
                    None => None,
                    Some(buf) => Some(Arc::new(encode_png(
                        &buf,
                        png::DeflateCompression::Level(3),
                    )?)),
                }
            };
            let size = encoded.as_ref().map(|p| p.len()).unwrap_or(0) + 64;
            st.tiles
                .lock()
                .unwrap()
                .put(key.clone(), encoded.clone(), size);
            Ok((encoded, meta.mtime_ms))
        })
        .map(|(tile, _)| TileResp::Full(tile, etag));
    }

    let (index, gen, buckets) = get_index(st, &map)?;
    let dir_hash = hash_path(&index.dir);
    // A tile covering at most WARM_SYNC_BUDGET regions (z >= -5) always
    // composes every one of them, decoded or from thumbnails, so its content
    // depends only on those regions — never on cache warmth. Stamping it by
    // the covered regions instead of the map generation keeps it cached (and
    // lets browsers revalidate) across the generation bumps that live play
    // and warm-up produce for unrelated areas. Deeper tiles can fall back to
    // coverage rectangles or stale imagery, so they keep the generation.
    let span = 1i64 << (-z);
    let content_stamped = span * span <= WARM_SYNC_BUDGET as i64;
    let stamp = if content_stamped {
        let mut in_range =
            regions_in_range(&index, &buckets, x as i64 * span, y as i64 * span, span);
        // Bucket order is HashMap order, which changes with every index
        // rebuild; the stamp must not, or every live change anywhere would
        // re-decode every mid-zoom tile. Sort so unchanged content keeps its
        // ETag.
        in_range.sort_unstable();
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        in_range.len().hash(&mut h);
        for &((rx, rz), mtime) in &in_range {
            (rx, rz, mtime).hash(&mut h);
        }
        h.finish()
    } else {
        gen
    };
    let etag = tile_etag(dir_hash, z, x, y, stamp);
    if inm_matches(&inm, &etag) {
        return Ok(TileResp::NotModified(etag));
    }
    let key = TileKey {
        map: map.clone(),
        db: None,
        tint: 0, // not a highlight tile
        z,
        x,
        y,
        stamp,
    };
    if let Some(hit) = st.tiles.lock().unwrap().get(&key) {
        return Ok(TileResp::Full(hit.clone(), etag));
    }
    single_flight(st, &key, || {
        // A zoomed-out tile is the expensive kind, so re-check the cache: the
        // request we queued behind may have been rendering exactly this.
        if let Some(hit) = st.tiles.lock().unwrap().get(&key) {
            return Ok((hit.clone(), stamp));
        }
        let composed = tile_rgba(st, &index, &buckets, &map, z, x, y)?;
        let fast = png::DeflateCompression::FdeflateUltraFast;
        let (encoded, imagery): (EncodedTile, bool) = match composed {
            Composed::Empty => (None, false),
            Composed::Imagery(buf) => (Some(Arc::new(encode_png(&buf, fast)?)), true),
            Composed::Rects(buf) => (Some(Arc::new(encode_png(&buf, fast)?)), false),
            // Cached imagery from before the caches went cold; still imagery.
            Composed::Stale(png) => (Some(png), true),
        };
        let size = encoded.as_ref().map(|p| p.len()).unwrap_or(0) + 64;
        st.tiles
            .lock()
            .unwrap()
            .put(key.clone(), encoded.clone(), size);
        if imagery {
            let mut stale = st.stale_stamps.lock().unwrap();
            if stale.len() > 200_000 {
                stale.clear(); // safety valve; repopulates as tiles render
            }
            stale.insert((map.clone(), z, x, y), stamp);
        }
        Ok((encoded, stamp))
    })
    .map(|(tile, _)| TileResp::Full(tile, etag))
}

/// What an overzoom compose produced.
enum Composed {
    /// No regions in range.
    Empty,
    /// Real imagery from thumbnails/decodes.
    Imagery(Vec<u8>),
    /// Coverage rectangles (index-only fallback).
    Rects(Vec<u8>),
    /// A previously-encoded imagery PNG served while the caches re-warm.
    Stale(Arc<Vec<u8>>),
}

/// Which per-region source a compose draws from at this zoom.
#[derive(PartialEq, Clone, Copy)]
enum Tier {
    /// cell <= MIP px: the deep-zoom 8px thumbnails.
    Mip,
    /// cell <= THUMB px: the 32px thumbnails.
    Thumb,
    /// Bigger cells: full region decodes.
    Full,
}

/// The subset of `in_range` whose tier source is not already in RAM (each
/// costs a decode — or a store read after `prefetch_store`). Returning the
/// regions themselves lets the warm queue work on exactly these instead of an
/// arbitrary prefix of the range, which is what makes warm-up converge.
fn cold_regions(
    st: &AppState,
    map: &MapId,
    in_range: &[((i32, i32), u64)],
    tier: Tier,
) -> Vec<((i32, i32), u64)> {
    match tier {
        Tier::Full => in_range.to_vec(),
        Tier::Thumb => {
            let mut thumbs = st.thumbs.lock().unwrap();
            in_range
                .iter()
                .filter(|&&((rx, rz), mtime_ms)| {
                    thumbs.get(&thumb_key(map, rx, rz, mtime_ms)).is_none()
                })
                .copied()
                .collect()
        }
        Tier::Mip => {
            // A 32px thumbnail in RAM counts as warm too: deriving the 8px
            // mip from it is a downscale, not a decode.
            let mut cold: Vec<((i32, i32), u64)> = {
                let mut mips = st.mips.lock().unwrap();
                in_range
                    .iter()
                    .filter(|&&((rx, rz), mtime_ms)| {
                        mips.get(&thumb_key(map, rx, rz, mtime_ms)).is_none()
                    })
                    .copied()
                    .collect()
            };
            let mut thumbs = st.thumbs.lock().unwrap();
            cold.retain(|&((rx, rz), mtime_ms)| {
                thumbs.get(&thumb_key(map, rx, rz, mtime_ms)).is_none()
            });
            cold
        }
    }
}

/// The thumbnail store's key for a layer directory. A see-through-roof view
/// is different imagery of the same regions, so it gets its own rows instead
/// of overwriting the plain ones. The separator is a control character, which
/// no real path carries.
fn store_dir(index: &RegionIndex, map: &MapId) -> String {
    /// No real path carries a control character, so a variant can never be
    /// confused with a directory that happens to be named like one.
    const SEP: char = '\u{1}';
    let dir = index.dir.display().to_string();
    match map.roof {
        Some((o, s)) => format!("{dir}{SEP}roof{o},{s}"),
        None => dir,
    }
}

fn thumb_key(map: &MapId, rx: i32, rz: i32, mtime_ms: u64) -> ThumbKey {
    ThumbKey {
        map: map.clone(),
        rx,
        rz,
        mtime_ms,
    }
}

/// Loads every stored thumbnail the tile needs into the RAM tier in one bbox
/// query, so the cold count afterwards reflects true decodes only. This is
/// what keeps a warmed archive warm across evictions and restarts.
fn prefetch_store(
    st: &AppState,
    index: &RegionIndex,
    map: &MapId,
    x0: i64,
    y0: i64,
    span: i64,
    tier: Tier,
) {
    let Some(store) = &st.pyramid else { return };
    let (Ok(rx0), Ok(rz0)) = (i32::try_from(x0), i32::try_from(y0)) else {
        return;
    };
    let rx1 = i32::try_from(x0 + span - 1).unwrap_or(i32::MAX);
    let rz1 = i32::try_from(y0 + span - 1).unwrap_or(i32::MAX);
    let dir = store_dir(index, map);
    // A deep tile's bbox can cover most of the store; loading it again cannot
    // find anything new until the RAM tier has dropped something (see
    // `prefetched`). Read before the load, so an eviction during it counts.
    let pf_key = (dir.clone(), x0, y0, span, tier == Tier::Thumb);
    let evictions = match tier {
        Tier::Thumb => st.thumbs.lock().unwrap().evictions(),
        Tier::Mip => st.mips.lock().unwrap().evictions(),
        Tier::Full => return,
    };
    {
        let mut seen = st.prefetched.lock().unwrap();
        if seen.get(&pf_key) == Some(&evictions) {
            return;
        }
        if seen.len() > 4096 {
            seen.clear();
        }
        seen.insert(pf_key, evictions);
    }
    let rows = store.load_bbox(&dir, rx0, rz0, rx1, rz1, tier == Tier::Thumb);
    if rows.is_empty() {
        return;
    }
    match tier {
        Tier::Thumb => {
            let mut thumbs = st.thumbs.lock().unwrap();
            for (rx, rz, mtime, blob) in rows {
                let live = index.entries.get(&(rx, rz)).map(|m| m.mtime_ms);
                if live != Some(mtime) || blob.len() != THUMB * THUMB * 4 {
                    continue;
                }
                let key = thumb_key(map, rx, rz, mtime);
                if thumbs.get(&key).is_none() {
                    let size = blob.len() + THUMB_ENTRY_OVERHEAD;
                    thumbs.put(key, Arc::new(blob), size);
                }
            }
        }
        Tier::Mip => {
            let mut mips = st.mips.lock().unwrap();
            for (rx, rz, mtime, blob) in rows {
                let live = index.entries.get(&(rx, rz)).map(|m| m.mtime_ms);
                if live != Some(mtime) || blob.len() != MIP * MIP * 4 {
                    continue;
                }
                let key = thumb_key(map, rx, rz, mtime);
                if mips.get(&key).is_none() {
                    let size = blob.len() + THUMB_ENTRY_OVERHEAD;
                    mips.put(key, Arc::new(blob), size);
                }
            }
        }
        Tier::Full => {}
    }
}

/// The last imagery PNG this tile rendered, if it is still in the tile cache.
fn stale_tile(st: &AppState, map: &MapId, z: i32, x: i32, y: i32) -> Option<Arc<Vec<u8>>> {
    let stamp = st
        .stale_stamps
        .lock()
        .unwrap()
        .get(&(map.clone(), z, x, y))
        .copied()?;
    let key = TileKey {
        map: map.clone(),
        db: None,
        tint: 0, // not a highlight tile
        z,
        x,
        y,
        stamp,
    };
    st.tiles.lock().unwrap().get(&key).cloned().flatten()
}

fn tile_rgba(
    st: &Arc<AppState>,
    index: &RegionIndex,
    buckets: &RegionBuckets,
    map: &MapId,
    z: i32,
    x: i32,
    y: i32,
) -> Result<Composed, String> {
    if z == 0 {
        let Some(path) = index.region_path(x, y) else {
            return Ok(Composed::Empty);
        };
        return Ok(match render_native(st, map, &path)? {
            Some(buf) => Composed::Imagery(buf),
            None => Composed::Empty,
        });
    }

    let span = 1i64 << (-z); // regions per tile axis
    let x0 = x as i64 * span;
    let y0 = y as i64 * span;
    let in_range = regions_in_range(index, buckets, x0, y0, span);
    if in_range.is_empty() {
        return Ok(Composed::Empty);
    }

    // Real imagery for as long as the work is affordable. Regions whose
    // thumbnail is already cached (RAM, or the persistent store after a
    // prefetch) are nearly free, so only the ones that still need decoding
    // count against the budget: a warmed pyramid keeps drawing imagery at
    // zoom levels a cold one cannot afford. `cell == 0` (a region smaller
    // than a pixel) composes sub-pixel from the mip tier — the whole-archive
    // zooms must show real terrain colors, not just coverage rectangles.
    let cell = if -z < 10 { TILE >> (-z) } else { 0 };
    {
        let tier = if cell == 0 || cell <= MIP {
            Tier::Mip
        } else if cell <= THUMB {
            Tier::Thumb
        } else {
            Tier::Full
        };
        let mut cold = cold_regions(st, map, &in_range, tier);
        // A bbox prefetch is one query for the whole tile; otherwise the
        // compose looks each cold region up on its own, and all those lookups
        // queue on the store's one read connection. A 32px-tier bbox is at
        // most 32x32 regions, a few ms to read, so a cold screen after a
        // restart prefetches. A mip-tier bbox can hold tens of thousands of
        // rows, mostly warm ones, so it is read only when the compose would
        // otherwise be refused.
        let prefetch_over = match tier {
            Tier::Thumb => PREFETCH_MIN,
            Tier::Mip => WARM_SYNC_BUDGET,
            Tier::Full => usize::MAX,
        };
        if cold.len() > prefetch_over {
            prefetch_store(st, index, map, x0, y0, span, tier);
            cold = cold_regions(st, map, &cold, tier);
        }
        // Decoding thousands of cold regions inline means a viewer staring at
        // nothing for a minute. Past the synchronous budget, answer now — with
        // the tile's previous imagery if it is still cached, else coverage
        // rectangles — and build the thumbnails in the background; the live
        // socket tells the viewer to re-fetch once they exist.
        if cold.len() > WARM_SYNC_BUDGET {
            schedule_warm(st, map, &cold);
            if let Some(png) = stale_tile(st, map, z, x, y) {
                return Ok(Composed::Stale(png));
            }
        } else {
            let opts = render_opts_for(st, map);
            use rayon::prelude::*;
            if cell == 0 {
                // Sub-pixel: average each region's mip to one color and
                // accumulate it (alpha-weighted) into its output pixel.
                let regions_per_px = ((span as usize) / TILE) * ((span as usize) / TILE);
                let dots: Vec<(usize, [f32; 4])> = in_range
                    .par_iter()
                    .filter_map(|&((rx, rz), mtime_ms)| {
                        let mip = region_mip(st, index, map, rx, rz, mtime_ms, &opts)?;
                        let (mut r, mut g, mut b, mut a) = (0f32, 0f32, 0f32, 0f32);
                        for i in (0..mip.len()).step_by(4) {
                            let al = mip[i + 3] as f32 / 255.0;
                            r += mip[i] as f32 * al;
                            g += mip[i + 1] as f32 * al;
                            b += mip[i + 2] as f32 * al;
                            a += al;
                        }
                        if a <= 0.0 {
                            return None;
                        }
                        let px_x = ((rx as i64 - x0) as usize * TILE) / span as usize;
                        let px_y = ((rz as i64 - y0) as usize * TILE) / span as usize;
                        Some((px_y * TILE + px_x, [r, g, b, a]))
                    })
                    .collect();
                let mut acc = vec![0f32; TILE * TILE * 4];
                for (i, [r, g, b, a]) in dots {
                    acc[i * 4] += r;
                    acc[i * 4 + 1] += g;
                    acc[i * 4 + 2] += b;
                    acc[i * 4 + 3] += a;
                }
                let mut out = vec![0u8; TILE * TILE * 4];
                let full = (MIP * MIP) as f32; // per-region alpha sum of a fully opaque mip
                for i in 0..TILE * TILE {
                    let a = acc[i * 4 + 3];
                    if a <= 0.0 {
                        continue;
                    }
                    out[i * 4] = (acc[i * 4] / a).min(255.0) as u8;
                    out[i * 4 + 1] = (acc[i * 4 + 1] / a).min(255.0) as u8;
                    out[i * 4 + 2] = (acc[i * 4 + 2] / a).min(255.0) as u8;
                    // Coverage: how much of the pixel's region slots hold
                    // opaque terrain. Sparse exploration stays translucent.
                    let coverage = a / (full * regions_per_px as f32);
                    out[i * 4 + 3] = (coverage.min(1.0) * 255.0).max(64.0) as u8;
                }
                return Ok(Composed::Imagery(out));
            }
            let cells: Vec<((usize, usize), Vec<u8>)> = in_range
                .par_iter()
                .filter_map(|&((rx, rz), mtime_ms)| {
                    let small = match tier {
                        Tier::Mip => {
                            let mip = region_mip(st, index, map, rx, rz, mtime_ms, &opts)?;
                            if cell == MIP {
                                mip.as_ref().clone()
                            } else {
                                downscale_box_from(&mip, MIP, cell)
                            }
                        }
                        Tier::Thumb => {
                            let thumb = region_thumb(st, index, map, rx, rz, mtime_ms, &opts)?;
                            if cell == THUMB {
                                thumb.as_ref().clone()
                            } else {
                                downscale_box_from(&thumb, THUMB, cell)
                            }
                        }
                        Tier::Full => {
                            let rgba = render_region_at(st, index, rx, rz, &opts)?;
                            downscale_box_from(&rgba, TILE, cell)
                        }
                    };
                    Some((
                        ((rx as i64 - x0) as usize, (rz as i64 - y0) as usize),
                        small,
                    ))
                })
                .collect();
            let mut out = vec![0u8; TILE * TILE * 4];
            for ((gx, gy), small) in &cells {
                for cy in 0..cell {
                    let dst = ((gy * cell + cy) * TILE + gx * cell) * 4;
                    let src = cy * cell * 4;
                    out[dst..dst + cell * 4].copy_from_slice(&small[src..src + cell * 4]);
                }
            }
            return Ok(Composed::Imagery(out));
        }
    }

    // Beyond the imagery budget: coverage rectangles straight from the index.
    let mut out = vec![0u8; TILE * TILE * 4];
    let px_per_region = (TILE as f64) / span as f64;
    let cell = px_per_region.ceil().max(1.0) as usize;
    for &((rx, rz), mtime_ms) in &in_range {
        let (rx, rz) = (rx as i64, rz as i64);
        let px = ((rx - x0) as f64 * px_per_region) as usize;
        let py = ((rz - y0) as f64 * px_per_region) as usize;
        // Age tint: newer = brighter steel blue, older = darker slate.
        let age_days = now_ms().saturating_sub(mtime_ms) / 86_400_000;
        let t = (age_days as f32 / 720.0).min(1.0); // 2 years fade
        let color = [
            (110.0 - 40.0 * t) as u8,
            (150.0 - 60.0 * t) as u8,
            (190.0 - 80.0 * t) as u8,
            230,
        ];
        for dy in 0..cell {
            for dx in 0..cell {
                let (ax, ay) = (px + dx, py + dy);
                if ax < TILE && ay < TILE {
                    let i = (ay * TILE + ax) * 4;
                    out[i..i + 4].copy_from_slice(&color);
                }
            }
        }
    }
    Ok(Composed::Rects(out))
}

/// Render options for one map layer: nether-type dimensions get their ambient
/// light and logical height, and the selected cave layer forces every tile's
/// cave mode so legacy tiles without a stored value follow the layer they sit
/// in. Falls back to overworld defaults when the map cannot be resolved.
fn render_opts_for(st: &AppState, map: &MapId) -> RenderOpts {
    let mut opts = RenderOpts {
        cave_override: map.cave,
        roof: map
            .roof
            .map(|(obsidian, snow)| xaero_core::render::RoofAlpha { obsidian, snow }),
        ..Default::default()
    };
    let worlds = st.worlds.read().unwrap().clone();
    let nether = worlds
        .get(map.world)
        .and_then(|we| we.world.dims.get(map.dim))
        .is_some_and(|dim| dim.dimension_type() == Some(Dimension::Nether));
    if nether {
        opts.dim_ambient = 0.1;
        opts.logical_height = 128;
    }
    opts
}

/// The on-disk folder holding a map's region files, without touching (or
/// building) the region index.
fn layer_dir_for(st: &AppState, map: &MapId) -> Result<PathBuf, String> {
    let worlds = st.worlds.read().unwrap().clone();
    let we = worlds.get(map.world).ok_or("no such world")?;
    let dim = we.world.dims.get(map.dim).ok_or("no such dimension")?;
    let mw = dim.multiworlds.get(map.mw).ok_or("no such multiworld")?;
    let wm = we
        .world
        .world_map_path
        .as_ref()
        .ok_or("world has no map data")?;
    Ok(layer_dir(wm, &dim.folder, &mw.id, map.cave))
}

/// Renders one region file at native resolution. `Ok(None)` when the region is
/// missing or unusable — never an error, so a single bad file cannot fail the
/// request.
fn render_native(
    st: &AppState,
    map: &MapId,
    path: &std::path::Path,
) -> Result<Option<Vec<u8>>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        // Region vanished mid-rename; treat as empty rather than erroring.
        Err(_) => return Ok(None),
    };
    let dec = match xaero_core::read_region_container(&bytes)
        .and_then(|stream| xaero_core::decode_region(&stream))
    {
        Ok(dec) => dec,
        Err(e) => {
            note_unreadable(st, path, &e.to_string());
            return Ok(None);
        }
    };
    if dec.truncated {
        note_unreadable(
            st,
            path,
            &format!("truncated region ({} bytes unread)", dec.trailing),
        );
    }
    let opts = render_opts_for(st, map);
    Ok(Some(xaero_core::render::render_region(&dec, &st.ct, &opts)))
}

/// Regions covered by a zoomed-out tile, found through the bucket grid.
///
/// Tiles are power-of-two sized and aligned, so a tile either sits within one
/// bucket or covers whole buckets; both cases visit only buckets that can
/// contain a hit, which is what keeps this off the full index.
fn regions_in_range(
    index: &RegionIndex,
    buckets: &RegionBuckets,
    x0: i64,
    y0: i64,
    span: i64,
) -> Vec<((i32, i32), u64)> {
    let bucket = BUCKET as i64;
    let bx0 = x0.div_euclid(bucket);
    let bz0 = y0.div_euclid(bucket);
    let bx1 = (x0 + span - 1).div_euclid(bucket);
    let bz1 = (y0 + span - 1).div_euclid(bucket);
    let mut out = Vec::new();
    for bx in bx0..=bx1 {
        for bz in bz0..=bz1 {
            let Ok(bx) = i32::try_from(bx) else { continue };
            let Ok(bz) = i32::try_from(bz) else { continue };
            let Some(list) = buckets.get(&(bx, bz)) else {
                continue;
            };
            for &(rx, rz) in list {
                if (rx as i64) >= x0
                    && (rx as i64) < x0 + span
                    && (rz as i64) >= y0
                    && (rz as i64) < y0 + span
                {
                    if let Some(meta) = index.entries.get(&(rx, rz)) {
                        out.push(((rx, rz), meta.mtime_ms));
                    }
                }
            }
        }
    }
    out
}

/// Why a region produced no imagery.
enum RegionMiss {
    /// Not in the index, or vanished/unreadable on disk — normal on a live
    /// archive mid-rename, and not worth remembering.
    Gone,
    /// Read fine but will not decode: reported to diagnostics, and worth
    /// remembering so it is not re-read on every warm round.
    Undecodable,
}

/// Decodes and renders one region at full size.
fn render_region_checked(
    st: &AppState,
    index: &RegionIndex,
    rx: i32,
    rz: i32,
    opts: &RenderOpts,
) -> Result<Vec<u8>, RegionMiss> {
    let path = index.region_path(rx, rz).ok_or(RegionMiss::Gone)?;
    let bytes = std::fs::read(&path).map_err(|_| RegionMiss::Gone)?;
    match xaero_core::read_region_container(&bytes)
        .and_then(|stream| xaero_core::decode_region(&stream))
    {
        Ok(dec) => Ok(xaero_core::render::render_region(&dec, &st.ct, opts)),
        Err(e) => {
            note_unreadable(st, &path, &e.to_string());
            Err(RegionMiss::Undecodable)
        }
    }
}

/// Decodes and renders one region at full size. `None` when the file is gone,
/// unreadable or undecodable — a bad region must leave a hole, never fail the
/// whole tile.
fn render_region_at(
    st: &AppState,
    index: &RegionIndex,
    rx: i32,
    rz: i32,
    opts: &RenderOpts,
) -> Option<Vec<u8>> {
    render_region_checked(st, index, rx, rz, opts).ok()
}

/// Background thumbnail work, one entry per tile request that ran past the
/// synchronous budget. Newest first — the current view has priority.
struct WarmQueue {
    jobs: Mutex<VecDeque<WarmJob>>,
    running: AtomicBool,
}

struct WarmJob {
    map: MapId,
    work: Vec<((i32, i32), u64)>,
}

/// Queues a tile's cold regions for background thumbnailing and makes sure a
/// worker is draining the queue. Newest request first: the zoom level being
/// looked at right now always warms before areas the viewer already left, and
/// a request that arrives while the worker is busy queues instead of being
/// dropped. One worker thread total, so a 1M-region archive can never have a
/// job per pan all competing for the same cores. Callers pass only regions
/// that are actually cold, and coordinates already queued for the map are not
/// queued twice — every job makes real progress, so warm-up converges.
fn schedule_warm(st: &Arc<AppState>, map: &MapId, cold: &[((i32, i32), u64)]) {
    {
        let mut jobs = st.warm.jobs.lock().unwrap();
        let queued: std::collections::HashSet<(i32, i32)> = jobs
            .iter()
            .filter(|j| j.map == *map)
            .flat_map(|j| j.work.iter().map(|w| w.0))
            .collect();
        let work: Vec<((i32, i32), u64)> = cold
            .iter()
            .filter(|w| !queued.contains(&w.0))
            .take(WARM_JOB_CAP)
            .copied()
            .collect();
        if !work.is_empty() {
            jobs.push_front(WarmJob {
                map: map.clone(),
                work,
            });
            while jobs.len() > WARM_QUEUE_CAP {
                jobs.pop_back(); // the oldest view loses its slot, never the newest
            }
        } else if jobs.is_empty() {
            return; // nothing new and nothing queued: no worker needed
        }
    }
    if st
        .warm
        .running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return; // the running worker picks the new job up next
    }
    let st = st.clone();
    std::thread::spawn(move || {
        // Clear the flag even if a render panics.
        struct Done {
            st: Arc<AppState>,
            armed: bool,
        }
        impl Drop for Done {
            fn drop(&mut self) {
                if self.armed {
                    self.st.warm.running.store(false, Ordering::Release);
                }
            }
        }
        let mut done = Done {
            st: st.clone(),
            armed: true,
        };
        loop {
            let job = st.warm.jobs.lock().unwrap().pop_front();
            let Some(job) = job else {
                // Queue drained. Release the flag, then close the race with an
                // enqueue that lost the CAS in the gap: retake the flag and
                // keep draining if something arrived.
                st.warm.running.store(false, Ordering::Release);
                done.armed = false;
                if !st.warm.jobs.lock().unwrap().is_empty()
                    && st
                        .warm
                        .running
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    done.armed = true;
                    continue;
                }
                return;
            };
            warm_job(&st, job);
        }
    });
}

/// Renders one job's thumbnails in WARM_CHUNK batches. Every finished chunk
/// bumps the map generation and tells viewers to refresh exactly those
/// regions, so imagery replaces coverage rectangles progressively instead of
/// after the whole job. Between chunks the worker yields to newer requests
/// (the remainder goes to the back of the queue): the current view always
/// renders first. Cached thumbnails make requeued work nearly free.
fn warm_job(st: &Arc<AppState>, job: WarmJob) {
    let Ok((index, _, _)) = get_index(st, &job.map) else {
        return;
    };
    let opts = render_opts_for(st, &job.map);
    use rayon::prelude::*;
    let mut rest = job.work.as_slice();
    while !rest.is_empty() {
        let (chunk, tail) = rest.split_at(rest.len().min(WARM_CHUNK));
        rest = tail;
        let built: Vec<(i32, i32)> = chunk
            .par_iter()
            .filter(|&&((rx, rz), mtime_ms)| {
                region_thumb(st, &index, &job.map, rx, rz, mtime_ms, &opts).is_some()
            })
            .map(|&((rx, rz), _)| (rx, rz))
            .collect();
        if !built.is_empty() {
            // Composed tiles are keyed by the map generation, so the cached
            // coverage-rectangle answers have to be retired before telling the
            // viewer to re-fetch — otherwise it would just get them again.
            // Re-rendering is cheap now: the thumbnails are warm.
            if let Some(cache) = st.indexes.write().unwrap().get_mut(&index_key(&job.map)) {
                cache.gen = st.generation.fetch_add(1, Ordering::Relaxed) + 1;
            }
            live::emit_tiles(st, &job.map, Some(&built), true);
        }
        if !rest.is_empty() {
            let mut jobs = st.warm.jobs.lock().unwrap();
            if !jobs.is_empty() {
                let work = rest.to_vec();
                jobs.push_back(WarmJob {
                    map: job.map.clone(),
                    work,
                });
                while jobs.len() > WARM_QUEUE_CAP {
                    jobs.pop_back();
                }
                return;
            }
        }
    }
}

/// A counting gate: at most `permits` holders at once, later callers wait.
struct RenderGate {
    free: Mutex<usize>,
    ready: std::sync::Condvar,
}

/// One holder's place in a [`RenderGate`], given back on drop (panics too).
struct RenderPermit<'a>(&'a RenderGate);

impl RenderGate {
    fn new(permits: usize) -> Self {
        RenderGate {
            free: Mutex::new(permits.max(1)),
            ready: std::sync::Condvar::new(),
        }
    }

    fn enter(&self) -> RenderPermit<'_> {
        let mut free = lock_ok(&self.free);
        while *free == 0 {
            free = self
                .ready
                .wait(free)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *free -= 1;
        RenderPermit(self)
    }
}

impl Drop for RenderPermit<'_> {
    fn drop(&mut self) {
        *lock_ok(&self.0.free) += 1;
        self.0.ready.notify_one();
    }
}

/// A tile render in progress, awaited by any later request for the same tile.
struct TileSlot {
    done: Mutex<Option<Result<(EncodedTile, u64), String>>>,
    ready: std::sync::Condvar,
}

/// Runs `render` once per tile key, with concurrent callers for the same key
/// waiting on the result instead of repeating the work.
///
/// The leader publishes its result even if `render` panics (the guard's `Drop`
/// turns a panic into an error for the waiters), so a follower can never block
/// forever.
fn single_flight<F>(st: &AppState, key: &TileKey, render: F) -> Result<(EncodedTile, u64), String>
where
    F: FnOnce() -> Result<(EncodedTile, u64), String>,
{
    let slot = {
        let mut inflight = st.inflight.lock().unwrap();
        match inflight.get(key) {
            Some(existing) => {
                let existing = existing.clone();
                drop(inflight);
                // Follower: wait for the leader to publish.
                let mut done = existing.done.lock().unwrap();
                while done.is_none() {
                    done = existing.ready.wait(done).unwrap();
                }
                return done
                    .clone()
                    .unwrap_or_else(|| Err("render abandoned".into()));
            }
            None => {
                let slot = Arc::new(TileSlot {
                    done: Mutex::new(None),
                    ready: std::sync::Condvar::new(),
                });
                inflight.insert(key.clone(), slot.clone());
                slot
            }
        }
    };

    struct Guard<'a> {
        st: &'a AppState,
        key: TileKey,
        slot: Arc<TileSlot>,
        published: bool,
    }
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.st.inflight.lock().unwrap().remove(&self.key);
            if !self.published {
                // The render panicked; unblock the waiters rather than
                // leaving them on the condvar forever.
                *self.slot.done.lock().unwrap() = Some(Err("render failed".into()));
            }
            self.slot.ready.notify_all();
        }
    }
    let mut guard = Guard {
        st,
        key: key.clone(),
        slot: slot.clone(),
        published: false,
    };

    let result = render();
    *slot.done.lock().unwrap() = Some(result.clone());
    guard.published = true;
    result
}

/// Most recent distinct unreadable regions to remember.
const UNREADABLE_CAP: usize = 200;

/// Records a region we could not use, for /api/diagnostics. Deduplicated by
/// path so one bad file re-requested by every pan cannot flood the list.
fn note_unreadable(st: &AppState, path: &std::path::Path, reason: &str) {
    let key = path.display().to_string();
    let mut list = st.unreadable.lock().unwrap();
    if list.iter().any(|(p, _)| p == &key) {
        return;
    }
    if list.len() >= UNREADABLE_CAP {
        list.pop_back();
    }
    eprintln!("region unreadable: {key}: {reason}");
    list.push_front((key, reason.to_string()));
}

/// Everything the server knows is wrong with the data it is serving.
async fn api_diagnostics(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let unreadable: Vec<(String, String)> = st.unreadable.lock().unwrap().iter().cloned().collect();
    let worlds = st.worlds.read().unwrap().clone();
    let unreadable: Vec<_> = unreadable
        .iter()
        .map(|(path, reason)| {
            let path = public_path(&st, &worlds, Path::new(path));
            serde_json::json!({ "path": path, "reason": reason })
        })
        .collect();
    let (tile_entries, tile_bytes) = {
        let t = st.tiles.lock().unwrap();
        (t.len(), t.bytes())
    };
    let (thumb_entries, thumb_bytes) = {
        let t = st.thumbs.lock().unwrap();
        (t.len(), t.bytes())
    };
    let (mip_entries, mip_bytes) = {
        let t = st.mips.lock().unwrap();
        (t.len(), t.bytes())
    };
    axum::Json(serde_json::json!({
        "unreadable": unreadable,
        "unreadableCapped": UNREADABLE_CAP,
        "caches": {
            "tileEntries": tile_entries,
            "tileBytes": tile_bytes,
            "thumbEntries": thumb_entries,
            "thumbBytes": thumb_bytes,
            "mipEntries": mip_entries,
            "mipBytes": mip_bytes,
            "pyramidStore": st.pyramid.is_some(),
            "previewChunks": st.preview.chunk_count(),
        },
    }))
}

/// A region's THUMB x THUMB thumbnail, rendering and caching it on first use.
///
/// This is the level-of-detail pyramid: every zoom from -4 outwards is composed
/// by downscaling these instead of decoding regions again. The key carries the
/// region's mtime, so an unrelated edit elsewhere in the map cannot evict it.
/// A decode also derives the 8px mip and persists both to the pyramid store,
/// so each on-disk region version costs at most one decode, ever. One that
/// does not decode is tried once per run.
fn region_thumb(
    st: &AppState,
    index: &RegionIndex,
    map: &MapId,
    rx: i32,
    rz: i32,
    mtime_ms: u64,
    opts: &RenderOpts,
) -> Option<Arc<Vec<u8>>> {
    let key = thumb_key(map, rx, rz, mtime_ms);
    if let Some(hit) = st.thumbs.lock().unwrap().get(&key) {
        return Some(hit.clone());
    }
    if let Some(store) = &st.pyramid {
        let dir = store_dir(index, map);
        if let Some((t32, t8)) = store.load_one(&dir, rx, rz, mtime_ms) {
            if t32.len() == THUMB * THUMB * 4 && t8.len() == MIP * MIP * 4 {
                let thumb = Arc::new(t32);
                st.thumbs.lock().unwrap().put(
                    key.clone(),
                    thumb.clone(),
                    thumb.len() + THUMB_ENTRY_OVERHEAD,
                );
                let mip = Arc::new(t8);
                st.mips
                    .lock()
                    .unwrap()
                    .put(key, mip.clone(), mip.len() + THUMB_ENTRY_OVERHEAD);
                return Some(thumb);
            }
        }
    }
    let (thumb, mip, decoded) = match render_region_checked(st, index, rx, rz, opts) {
        Ok(rgba) => {
            let thumb = Arc::new(downscale_box_from(&rgba, TILE, THUMB));
            let mip = Arc::new(downscale_box_from(&thumb, THUMB, MIP));
            (thumb, mip, true)
        }
        Err(RegionMiss::Gone) => return None,
        // A hole, remembered under this on-disk version like any other
        // thumbnail: the file is not read again on every warm round, and the
        // tile stops counting it as cold. In memory only — the next version
        // may well read the file, and must not find the hole in the store.
        Err(RegionMiss::Undecodable) => (
            Arc::new(vec![0u8; THUMB * THUMB * 4]),
            Arc::new(vec![0u8; MIP * MIP * 4]),
            false,
        ),
    };
    st.thumbs.lock().unwrap().put(
        key.clone(),
        thumb.clone(),
        thumb.len() + THUMB_ENTRY_OVERHEAD,
    );
    st.mips
        .lock()
        .unwrap()
        .put(key, mip.clone(), mip.len() + THUMB_ENTRY_OVERHEAD);
    if let Some(store) = st.pyramid.as_ref().filter(|_| decoded) {
        store.put(pyramid::ThumbRow {
            dir: store_dir(index, map),
            rx,
            rz,
            mtime_ms,
            t32: thumb.as_ref().clone(),
            t8: mip.as_ref().clone(),
        });
    }
    Some(thumb)
}

/// A region's MIP x MIP (8px) thumbnail — the deep-zoom tier. Derived from the
/// 32px thumbnail when that is at hand (RAM or store), decoded otherwise.
fn region_mip(
    st: &AppState,
    index: &RegionIndex,
    map: &MapId,
    rx: i32,
    rz: i32,
    mtime_ms: u64,
    opts: &RenderOpts,
) -> Option<Arc<Vec<u8>>> {
    let key = thumb_key(map, rx, rz, mtime_ms);
    if let Some(hit) = st.mips.lock().unwrap().get(&key) {
        return Some(hit.clone());
    }
    if let Some(thumb) = st.thumbs.lock().unwrap().get(&key).cloned() {
        let mip = Arc::new(downscale_box_from(&thumb, THUMB, MIP));
        st.mips
            .lock()
            .unwrap()
            .put(key, mip.clone(), mip.len() + THUMB_ENTRY_OVERHEAD);
        return Some(mip);
    }
    // region_thumb fills both tiers (store hit or fresh decode).
    region_thumb(st, index, map, rx, rz, mtime_ms, opts)?;
    st.mips.lock().unwrap().get(&key).cloned()
}

/// Alpha-weighted box downscale of a square RGBA buffer to `dst` x `dst`.
fn downscale_box_from(src: &[u8], src_size: usize, dst: usize) -> Vec<u8> {
    if dst == src_size {
        return src.to_vec();
    }
    let f = src_size / dst;
    let mut out = vec![0u8; dst * dst * 4];
    for cy in 0..dst {
        for cx in 0..dst {
            let mut acc = [0u64; 4];
            for sy in 0..f {
                let row = ((cy * f + sy) * src_size + cx * f) * 4;
                for sx in 0..f {
                    let si = row + sx * 4;
                    let a = src[si + 3] as u64;
                    acc[0] += src[si] as u64 * a;
                    acc[1] += src[si + 1] as u64 * a;
                    acc[2] += src[si + 2] as u64 * a;
                    acc[3] += a;
                }
            }
            let di = (cy * dst + cx) * 4;
            let n = (f * f) as u64;
            // Fully transparent source area contributes no colour at all.
            match std::num::NonZeroU64::new(acc[3]) {
                None => out[di..di + 4].copy_from_slice(&[0, 0, 0, 0]),
                Some(alpha) => {
                    out[di] = (acc[0] / alpha) as u8;
                    out[di + 1] = (acc[1] / alpha) as u8;
                    out[di + 2] = (acc[2] / alpha) as u8;
                    out[di + 3] = (acc[3] / n) as u8;
                }
            }
        }
    }
    out
}

// -------------------------------------------------------- highlight tiles --

/// Overlay color per XaeroPlus database (checked in order: first match wins).
const HL_ALPHA: u8 = 110;

/// `c=RRGGBB` overrides the overlay colour (a leading `#` is tolerated).
/// Absent or malformed falls back to the module's palette entry, so a stray
/// query never costs you the overlay. A *repeated* `c=` is a different matter:
/// the `Query` extractor rejects it with 400 before the handler runs.
#[derive(serde::Deserialize)]
struct HighlightTileQuery {
    c: Option<String>,
}

/// Parses `RRGGBB` (a leading `#` tolerated) into a packed 0x00RRGGBB.
fn parse_tint(raw: Option<&str>) -> Option<u32> {
    let hex = raw?.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

async fn highlight_tile(
    State(st): State<Arc<AppState>>,
    headers: header::HeaderMap,
    Query(q): Query<HighlightTileQuery>,
    AxPath((w, db, d, z, x, y)): AxPath<(usize, String, usize, i32, i32, i32)>,
) -> Response {
    if !(-16..=0).contains(&z) || db.contains('/') || db.contains('\\') || !db.ends_with(".db") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let tint = parse_tint(q.c.as_deref());
    let inm: Option<String> = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let tools = st.tools_enabled;
    let result = tokio::task::spawn_blocking(move || {
        highlight_tile_blocking(&st, w, &db, d, z, x, y, tint, inm)
    })
    .await
    .unwrap_or(Err("render task failed".into()));
    match result {
        Ok(TileResp::NotModified(etag)) => {
            (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response()
        }
        Ok(TileResp::Full(tile, etag)) => {
            let body = match tile {
                Some(png) => png.as_ref().clone(),
                None => empty_tile_png().to_vec(),
            };
            (
                [
                    (header::CONTENT_TYPE, "image/png".to_string()),
                    (header::CACHE_CONTROL, "no-cache".to_string()),
                    (header::ETAG, etag),
                ],
                body,
            )
                .into_response()
        }
        Err(e) => tile_failed(tools, e),
    }
}

/// An overlay tile with nothing to draw: this world has no folder for that
/// dimension, or no copy of that database.
///
/// That is data, not a failure. The merged ingest tree gains a dimension only
/// when someone uploads a *region* for it, while highlight rows for the same
/// dimension arrive on their own five-second sweep — so the rows routinely
/// land first. A per-player backup tree may never hold every dimension at all.
/// Answering those with 500 leaves the overlay dark and the log full; a hole
/// is what the rest of the map does with data it cannot read.
///
/// Stamped with the world-list version, which is bumped by exactly the rescans
/// that could supply the missing dimension or database — so the browser
/// revalidates when that changes and never in between. The caller reads it
/// before its world-list snapshot: read after, a rescan in between would stamp
/// the old list's empty answer with the new version, and it would never be
/// refetched.
///
/// The ETag carries no world/dim/db identity on purpose: every empty tile at a
/// coordinate is the same transparent PNG, so one browser cache entry serves
/// all of them. `dir_hash = 0` is that shared namespace, and a tile with
/// something to draw cannot fall into it — its stamp is a file mtime in
/// epoch-milliseconds while this one is the world-list version, a counter that
/// starts at 1 and only advances a step per rescan; the hash of a real database
/// path is a second, independent separator. If this ever returns anything but
/// `empty_tile_png()`, it has to hash its identity in the way the drawn path
/// does. `the_empty_overlay_etag_namespace_stays_separate` guards both halves.
fn empty_highlight_tile(version: u64, z: i32, x: i32, y: i32, inm: &Option<String>) -> TileResp {
    let etag = tile_etag(0, z, x, y, version);
    if inm_matches(inm, &etag) {
        TileResp::NotModified(etag)
    } else {
        TileResp::Full(None, etag)
    }
}

/// This world's handle on one XaeroPlus database, with its freshness stamp.
///
/// `Ok(None)` is "this world has no copy of it" — see [`empty_highlight_tile`].
/// `Err` is kept for a database that is there and will not open, which is a
/// real fault worth reporting.
///
/// The caller passes the `WorldEntry` it already resolved rather than us taking
/// the worlds lock again: `w` is a *positional* index, so a second snapshot
/// could name a different world than the one whose identity goes into the tile's
/// ETag, and it costs a lock and an Arc clone per tile to get there.
fn get_db(
    st: &AppState,
    w: usize,
    we: &WorldEntry,
    db_name: &str,
) -> Result<Option<(SharedDb, u64)>, String> {
    if !we.world.databases.iter().any(|d| d == db_name) {
        return Ok(None);
    }
    let Some(wm) = we.world.world_map_path.as_ref() else {
        return Ok(None);
    };
    let path = wm.join(db_name);
    // Live XaeroPlus DBs are WAL-mode: commits touch the -wal file long before
    // the .db, so the freshness stamp must consider both.
    let mtime = config::mtime_ms(&path).max(config::mtime_ms(&wm.join(format!("{db_name}-wal"))));
    let key = (w, db_name.to_string());
    if let Some(db) = st.dbs.lock().unwrap().get(&key) {
        return Ok(Some((db.clone(), mtime)));
    }
    let db = Arc::new(Mutex::new(xaero_db::open_readonly(&path)?));
    st.dbs.lock().unwrap().insert(key, db.clone());
    Ok(Some((db, mtime)))
}

#[allow(clippy::too_many_arguments)]
fn highlight_tile_blocking(
    st: &AppState,
    w: usize,
    db_name: &str,
    d: usize,
    z: i32,
    x: i32,
    y: i32,
    tint: Option<u32>,
    inm: Option<String>,
) -> Result<TileResp, String> {
    let version = st.worlds_version.load(Ordering::SeqCst);
    let worlds = st.worlds.read().unwrap().clone();
    let Some(we) = worlds.get(w) else {
        return Ok(empty_highlight_tile(version, z, x, y, &inm));
    };
    let Some(dim_key) = we
        .world
        .dims
        .get(d)
        .and_then(|dim| dim.dimension.as_ref())
        .map(|dd| dd.resource_key())
    else {
        return Ok(empty_highlight_tile(version, z, x, y, &inm));
    };

    let Some((db, mtime)) = get_db(st, w, we, db_name)? else {
        return Ok(empty_highlight_tile(version, z, x, y, &inm));
    };
    // Resolve the colour before it reaches either cache, so an explicit
    // `c=` that happens to equal the default shares the default's entries
    // instead of doubling them.
    let color = tint
        .map(|c| [(c >> 16) as u8, (c >> 8) as u8, c as u8])
        .or_else(|| xaero_db::highlight_db_info(db_name).map(|i| i.color))
        .unwrap_or([0xAA, 0xAA, 0xAA]);
    let tint = ((color[0] as u32) << 16) | ((color[1] as u32) << 8) | color[2] as u32;
    // The db path hash keeps a positional world index from revalidating
    // another world's overlay after a roots change; the dim index is in the
    // hash input because the same db serves several dimensions, and the tint
    // because it is painted into the bytes.
    let dir_hash = we
        .world
        .world_map_path
        .as_ref()
        .map(|wm| {
            hash_path(
                &wm.join(db_name)
                    .join(d.to_string())
                    .join(format!("{tint:06x}")),
            )
        })
        .unwrap_or(0);
    let etag = tile_etag(dir_hash, z, x, y, mtime);
    if inm_matches(&inm, &etag) {
        return Ok(TileResp::NotModified(etag));
    }
    let key = TileKey {
        map: MapId {
            world: w,
            dim: d,
            mw: 0,
            cave: None,
            roof: None,
        },
        db: Some(db_name.to_string()),
        tint,
        z,
        x,
        y,
        stamp: mtime,
    };
    if let Some(hit) = st.tiles.lock().unwrap().get(&key) {
        return Ok(TileResp::Full(hit.clone(), etag));
    }

    // A `db` event makes every viewer refetch the same overlay tiles at once;
    // without single-flight each would rerun the same aggregation, one after
    // another on the DB handle's mutex.
    single_flight(st, &key, || {
        if let Some(hit) = st.tiles.lock().unwrap().get(&key) {
            return Ok((hit.clone(), mtime));
        }
        // Tile spans 2^-z regions = 2^-z * 32 chunks per axis.
        let chunks_per_tile = (1i64 << (-z)) * 32;
        let cx0 = x as i64 * chunks_per_tile;
        let cz0 = y as i64 * chunks_per_tile;
        let grid = {
            let db = db.lock().unwrap();
            match db.table_for_dimension(&dim_key) {
                None => None,
                Some(table) => Some(db.tile_grid(
                    &table,
                    &xaero_db::TileQuery::new(db_name, cx0, cz0, chunks_per_tile, TILE),
                )?),
            }
        };
        // The old path pulled every matching row into memory: one world-zoom
        // tile over the real NewChunks DB materialised 14 million of them
        // (~336 MB). tile_grid aggregates per output cell inside SQLite
        // instead, so a tile costs the same no matter how many chunks it
        // covers.
        let encoded = match grid {
            Some(g) if !g.is_empty() => {
                let mut rgba = vec![0u8; TILE * TILE * 4];
                let lava = xaero_db::LavaColumnStyle::default();
                // LavaColumns stores a column height in the `foundTime`
                // column, not a timestamp; drawing every row would paint 92%
                // of the map that the game deliberately hides.
                let by_height = xaero_db::highlight_semantics(db_name).prefers_max();
                for cz in 0..g.cells {
                    for cx in 0..g.cells {
                        if g.count_at(cx, cz) == 0 {
                            continue;
                        }
                        let alpha = if by_height {
                            match g.value_at(cx, cz).and_then(|h| lava.alpha(h)) {
                                Some(a) => a,
                                None => continue,
                            }
                        } else {
                            HL_ALPHA
                        };
                        for dy in 0..g.cell_px {
                            for dx in 0..g.cell_px {
                                let (ax, ay) = (cx * g.cell_px + dx, cz * g.cell_px + dy);
                                if ax < TILE && ay < TILE {
                                    let i = (ay * TILE + ax) * 4;
                                    rgba[i] = color[0];
                                    rgba[i + 1] = color[1];
                                    rgba[i + 2] = color[2];
                                    rgba[i + 3] = alpha;
                                }
                            }
                        }
                    }
                }
                Some(Arc::new(encode_png(
                    &rgba,
                    png::DeflateCompression::FdeflateUltraFast,
                )?))
            }
            _ => None,
        };
        let size = encoded.as_ref().map(|p| p.len()).unwrap_or(0) + 64;
        st.tiles
            .lock()
            .unwrap()
            .put(key.clone(), encoded.clone(), size);
        Ok((encoded, mtime))
    })
    .map(|(tile, _)| TileResp::Full(tile, etag))
}

/// Locks a std mutex, taking the data back from a poisoned one: a panic in
/// some earlier holder must not turn every later request into a 500.
pub(crate) fn lock_ok<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn encode_png(rgba: &[u8], deflate: png::DeflateCompression) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(64 * 1024);
    {
        let mut enc = png::Encoder::new(&mut out, TILE as u32, TILE as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_deflate_compression(deflate);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server state over `roots` as `run` builds it, with the config and the
    /// ingest dir under `dir`, no pyramid store and no vault.
    pub(crate) fn test_state(roots: &[PathBuf], dir: &Path) -> Arc<AppState> {
        let config_path = dir.join("config.json");
        let (fs_tx, _) = tokio::sync::mpsc::unbounded_channel();
        Arc::new(AppState {
            worlds: RwLock::new(Arc::new(discover_worlds(roots))),
            ct: ColorTable::parse(COLORTABLE).unwrap(),
            indexes: RwLock::new(HashMap::new()),
            tiles: Mutex::new(ByteLru::new(64, 8 << 20)),
            thumbs: Mutex::new(ByteLru::new(1024, 8 << 20)),
            mips: Mutex::new(ByteLru::new(1024, 8 << 20)),
            pyramid: None,
            stale_stamps: Mutex::new(HashMap::new()),
            unreadable: Mutex::new(VecDeque::new()),
            inflight: Mutex::new(HashMap::new()),
            native_renders: RenderGate::new(4),
            index_inflight: Mutex::new(HashMap::new()),
            prefetched: Mutex::new(HashMap::new()),
            warm: WarmQueue {
                jobs: Mutex::new(VecDeque::new()),
                running: AtomicBool::new(false),
            },
            dbs: Mutex::new(HashMap::new()),
            vault: None,
            generation: AtomicU64::new(1 << 40),
            epoch: AtomicU64::new(1),
            worlds_version: AtomicU64::new(1),
            atlas_dir: None,
            atlas_sets: Vec::new(),
            tools_enabled: true,
            path_key: std::hash::RandomState::new(),
            jobs: Mutex::new(HashMap::new()),
            next_job: AtomicU64::new(1),
            live: live::LiveState::new(fs_tx),
            ingest: ingest::IngestState::new(HashMap::new()),
            preview: preview::PreviewState::new(),
            ingest_dir: dir.join("ingest"),
            ingest_no_caves: false,
            loopback_exempt: true,
            listen: ServerConfig::default().bind,
            cli_roots: roots.to_vec(),
            config: Mutex::new(ConfigCache {
                file: config::load(&config_path).unwrap(),
                stamp: config::file_stamp(&config_path),
                last_stat: std::time::Instant::now(),
            }),
            config_path,
            watcher: Mutex::new(None),
            recent: Mutex::new(VecDeque::new()),
        })
    }

    /// A fresh scratch dir for one test.
    pub(crate) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xt-server-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        canon(&dir)
    }

    fn mkdirs(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
    }

    fn surface(world: usize) -> MapId {
        MapId {
            world,
            dim: 0,
            mw: 0,
            cave: None,
            roof: None,
        }
    }

    /// Fills every positional cache for one map, as a viewer zoomed out over it
    /// would have.
    fn warm(st: &AppState, map: &MapId) {
        let dir = live::map_dir(&st.worlds.read().unwrap(), map).unwrap();
        let index = Arc::new(index_regions(&dir).unwrap());
        let buckets = Arc::new(build_buckets(&index));
        st.indexes.write().unwrap().insert(
            map.clone(),
            MapCache {
                index,
                gen: 7,
                buckets,
                built: std::time::Instant::now(),
            },
        );
        let key = TileKey {
            map: map.clone(),
            db: None,
            tint: 0,
            z: -4,
            x: 0,
            y: 0,
            stamp: 7,
        };
        st.tiles.lock().unwrap().put(key, None, 64);
        let thumb = thumb_key(map, 0, 0, 1);
        st.thumbs
            .lock()
            .unwrap()
            .put(thumb.clone(), Arc::new(vec![0; 4]), 4);
        st.mips.lock().unwrap().put(thumb, Arc::new(vec![0; 4]), 4);
        st.stale_stamps
            .lock()
            .unwrap()
            .insert((map.clone(), -4, 0, 0), 7);
    }

    /// Changes that land while a large folder is being listed are replayed
    /// onto its index, and a live batch may apply others at the same moment.
    /// Whichever finishes last must not undo the other.
    #[test]
    fn a_replay_keeps_what_a_live_batch_applied_meanwhile() {
        let dir = scratch("replay");
        let map_dir = dir.join("world-map/Multiplayer_a/null/mw$default");
        mkdirs(&map_dir);
        for name in ["0_0.zip", "1_0.zip", "2_0.zip"] {
            std::fs::write(map_dir.join(name), b"x").unwrap();
        }
        let st = test_state(std::slice::from_ref(&dir), &dir);
        let map = surface(0);
        warm(&st, &map);
        // The listing saw only the first region; the batch has added the
        // second, and the third is the one to replay.
        let listed = |names: &[(i32, i32)]| {
            let mut index = index_regions(&map_dir).unwrap();
            index.entries.retain(|at, _| names.contains(at));
            Arc::new(index)
        };
        let base = listed(&[(0, 0)]);
        st.indexes.write().unwrap().get_mut(&map).unwrap().index = listed(&[(0, 0), (1, 0)]);
        let (index, _, buckets) = replay_changes(&st, &map, base, 1, &[(2, 0)]);
        assert_eq!(index.entries.len(), 3);
        assert_eq!(buckets.values().map(|v| v.len()).sum::<usize>(), 3);
        let indexes = st.indexes.read().unwrap();
        assert!(Arc::ptr_eq(&indexes.get(&map).unwrap().index, &index));
        drop(indexes);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn cached(st: &AppState, map: &MapId) -> bool {
        st.indexes.read().unwrap().contains_key(map)
            && st.tiles.lock().unwrap().len() == 1
            && st.thumbs.lock().unwrap().len() == 1
            && st.mips.lock().unwrap().len() == 1
            && st
                .stale_stamps
                .lock()
                .unwrap()
                .contains_key(&(map.clone(), -4, 0, 0))
    }

    #[tokio::test]
    async fn a_rescan_that_only_appends_keeps_unrelated_maps_cached() {
        let dir = scratch("append");
        let (a, b) = (dir.join("a"), dir.join("b"));
        let world_a = a.join("world-map/Multiplayer_a");
        mkdirs(&world_a.join("null/mw$default"));
        std::fs::write(world_a.join("null/mw$default/0_0.zip"), b"x").unwrap();
        mkdirs(&b);
        let st = test_state(&[a.clone(), b.clone()], &dir);
        let map = surface(0);
        warm(&st, &map);
        let (epoch, gen) = (
            st.epoch.load(Ordering::SeqCst),
            st.generation.load(Ordering::SeqCst),
        );
        let mut events = st.live.tx.subscribe();

        // A new cave layer and a new dimension behind the existing one, a
        // database, and a whole world in the root after this one.
        mkdirs(&world_a.join("null/mw$default/caves/3"));
        mkdirs(&world_a.join("DIM-1/mw$default"));
        std::fs::write(world_a.join("XaeroPlusNewChunks.db"), b"").unwrap();
        mkdirs(&b.join("world-map/Multiplayer_b/null/mw$default"));
        rescan_roots(&st).await;

        let worlds = st.worlds.read().unwrap().clone();
        assert_eq!(worlds.len(), 2);
        assert_eq!(worlds[0].world.dims.len(), 2);
        assert!(cached(&st, &map), "an append dropped the archive's caches");
        assert_eq!(st.epoch.load(Ordering::SeqCst), epoch);
        assert_eq!(st.generation.load(Ordering::SeqCst), gen);
        assert_eq!(st.worlds_version.load(Ordering::SeqCst), 2);
        assert!(events.try_recv().unwrap().contains("\"state\""));

        // A world that sorts first moves every id after it: all caches go.
        mkdirs(&a.join("world-map/Multiplayer_0/null/mw$default"));
        rescan_roots(&st).await;
        assert!(st.indexes.read().unwrap().is_empty());
        assert_eq!(st.tiles.lock().unwrap().len(), 0);
        assert_eq!(st.thumbs.lock().unwrap().len(), 0);
        assert_eq!(st.mips.lock().unwrap().len(), 0);
        assert!(st.stale_stamps.lock().unwrap().is_empty());
        assert_eq!(st.epoch.load(Ordering::SeqCst), epoch + 2);
        assert_eq!(st.worlds_version.load(Ordering::SeqCst), 3);
        assert!(events.try_recv().unwrap().contains("\"state\""));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `test_state` as a password-protected server builds it.
    fn remote_state(roots: &[PathBuf], dir: &Path) -> Arc<AppState> {
        let mut st = Arc::into_inner(test_state(roots, dir)).unwrap();
        st.tools_enabled = false;
        Arc::new(st)
    }

    /// The connection info of a browser on the server's own machine.
    fn host_peer() -> axum::extract::ConnectInfo<SocketAddr> {
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 50000)))
    }

    async fn body_json(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn a_password_mode_viewer_gets_no_host_paths() {
        let dir = scratch("paths");
        let root = dir.join("instances/A/.minecraft");
        let world = root.join("world-map/Multiplayer_a");
        mkdirs(&world.join("null/mw$default"));
        let region = world.join("null/mw$default/0_0.zip");
        let roots = std::slice::from_ref(&root);

        let local = test_state(roots, &dir);
        let state = body_json(
            api_state(State(local.clone()), host_peer())
                .await
                .into_response(),
        )
        .await;
        assert_eq!(state["worlds"][0]["root"], root.display().to_string());
        assert_eq!(state["worlds"][0]["mapPath"], world.display().to_string());
        assert_eq!(state["ingestDir"], dir.join("ingest").display().to_string());

        let remote = remote_state(roots, &dir);
        let host = dir.display().to_string();
        let state = body_json(
            api_state(State(remote.clone()), host_peer())
                .await
                .into_response(),
        )
        .await;
        let key = state["worlds"][0]["root"].as_str().unwrap().to_string();
        assert!(
            key.ends_with("/.minecraft") && !key.contains(&host),
            "{key}"
        );
        assert!(state["worlds"][0]["mapPath"].is_null());
        assert!(state["ingestDir"].is_null());
        assert!(state["atlasDir"].is_null());
        // The viewer matches world entries across rescans by this key.
        let again = body_json(
            api_state(State(remote.clone()), host_peer())
                .await
                .into_response(),
        )
        .await;
        assert_eq!(again["worlds"][0]["root"], key.as_str());
        let resp = api_roots_get(State(remote.clone())).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        note_unreadable(&remote, &region, "bad");
        let diag = body_json(api_diagnostics(State(remote)).await.into_response()).await;
        let shown = diag["unreadable"][0]["path"].as_str().unwrap();
        assert_eq!(
            shown,
            format!("{key}/world-map/Multiplayer_a/null/mw$default/0_0.zip")
        );
        note_unreadable(&local, &region, "bad");
        let diag = body_json(api_diagnostics(State(local)).await.into_response()).await;
        assert_eq!(diag["unreadable"][0]["path"], region.display().to_string());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn only_the_hosts_own_browser_under_lan_gets_the_network_address() {
        let dir = scratch("lan-url");
        let local = test_state(&[], &dir);
        let state = body_json(api_state(State(local), host_peer()).await.into_response()).await;
        assert_eq!(state["lan"], false);
        assert!(state["lanUrl"].is_null());

        let mut st = Arc::into_inner(remote_state(&[], &dir)).unwrap();
        st.listen = ([0, 0, 0, 0], 45999).into();
        let lan = Arc::new(st);
        let friend = axum::extract::ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 50000)));
        let state = body_json(api_state(State(lan.clone()), friend).await.into_response()).await;
        assert_eq!(state["lan"], true);
        assert!(state["lanUrl"].is_null());
        let state = body_json(api_state(State(lan), host_peer()).await.into_response()).await;
        assert_eq!(state["lan"], true);
        match lan_ip() {
            Some(ip) => assert_eq!(state["lanUrl"], format!("http://{ip}:45999")),
            None => assert!(state["lanUrl"].is_null()),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn only_the_local_user_removes_markers() {
        let dir = scratch("players");
        let remote = remote_state(&[], &dir);
        let req = PlayerRequest {
            player: "Alice".into(),
        };
        let resp = api_players_remove(State(remote), axum::Json(req)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let local = test_state(&[], &dir);
        let req = PlayerRequest {
            player: "Alice".into(),
        };
        let resp = api_players_remove(State(local), axum::Json(req)).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_foreign_page_cannot_post_without_a_body() {
        let req = |method: &str, path: &str, origin: Option<&str>| {
            let mut b = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "127.0.0.1:45746");
            if let Some(o) = origin {
                b = b.header(header::ORIGIN, o);
            }
            b.body(axum::body::Body::empty()).unwrap()
        };
        let evil = Some("http://evil.example");
        assert!(cross_site_write(&req("POST", "/api/refresh", evil)));
        assert!(cross_site_write(&req(
            "POST",
            "/api/vault/sync",
            Some("null")
        )));
        assert!(cross_site_write(&req("DELETE", "/api/players", evil)));
        // The viewer itself, the addon and curl send no foreign Origin.
        let own = Some("http://127.0.0.1:45746");
        assert!(!cross_site_write(&req("POST", "/api/refresh", own)));
        assert!(!cross_site_write(&req("POST", "/api/refresh", None)));
        assert!(!cross_site_write(&req("GET", "/api/state", evil)));
        assert!(!cross_site_write(&req("POST", "/ingest/v1/position", evil)));
    }

    #[test]
    fn one_address_holds_at_most_its_share_of_connections() {
        let slots = PeerSlots::default();
        let a: std::net::IpAddr = [192, 168, 1, 7].into();
        let b: std::net::IpAddr = [192, 168, 1, 8].into();
        let mut held: Vec<PeerSlot> = (0..PEER_CONN_CAP).map(|_| slots.take(a).unwrap()).collect();
        assert!(slots.take(a).is_none());
        let other = slots.take(b).unwrap();
        held.pop();
        held.push(slots.take(a).expect("a closed connection frees its slot"));
        drop(held);
        drop(other);
        assert!(slots.0.lock().unwrap().is_empty());
    }

    #[test]
    fn positions_kept_only_when_nothing_moved() {
        let dir = scratch("positions");
        let world = dir.join("world-map/Multiplayer_a");
        mkdirs(&world.join("null/mw$a"));
        let roots = std::slice::from_ref(&dir);
        let before = discover_worlds(roots);
        // A multiworld that sorts before the existing one shifts its index.
        mkdirs(&world.join("null/mw$0"));
        let shifted = discover_worlds(roots);
        assert!(!keeps_positions(&before, &shifted));
        // One after it does not, and the two lists differ in shape.
        std::fs::remove_dir(world.join("null/mw$0")).unwrap();
        mkdirs(&world.join("null/mw$b"));
        let appended = discover_worlds(roots);
        assert!(keeps_positions(&before, &appended));
        assert!(!keeps_positions(&appended, &before));
        // An unchanged tree has the same shape both ways.
        let again = discover_worlds(roots);
        assert!(keeps_positions(&appended, &again) && keeps_positions(&again, &appended));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_roof_view_shares_the_plain_views_index() {
        let dir = scratch("roof");
        let world = dir.join("world-map/Multiplayer_a");
        mkdirs(&world.join("null/mw$default"));
        std::fs::write(world.join("null/mw$default/0_0.zip"), b"x").unwrap();
        let st = test_state(std::slice::from_ref(&dir), &dir);
        let roof = MapId {
            roof: Some((95, 10)),
            ..surface(0)
        };
        let (index, _, _) = get_index(&st, &roof).unwrap();
        assert!(index.entries.contains_key(&(0, 0)));
        let keys: Vec<MapId> = st.indexes.read().unwrap().keys().cloned().collect();
        // Live invalidation only ever names the roofless id.
        assert_eq!(keys, vec![surface(0)]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_overlay_tint_overrides() {
        assert_eq!(parse_tint(Some("ff3b30")), Some(0xff_3b_30));
        assert_eq!(parse_tint(Some("#ff3b30")), Some(0xff_3b_30));
        assert_eq!(parse_tint(Some(" #FF3B30 ")), Some(0xff_3b_30));
        assert_eq!(parse_tint(Some("000000")), Some(0));
        // Anything that is not exactly six hex digits falls back to the
        // palette colour rather than costing the viewer its overlay.
        assert_eq!(parse_tint(None), None);
        assert_eq!(parse_tint(Some("")), None);
        assert_eq!(parse_tint(Some("fff")), None);
        assert_eq!(parse_tint(Some("ff3b30a")), None);
        assert_eq!(parse_tint(Some("gg3b30")), None);
        assert_eq!(parse_tint(Some("#")), None);
    }

    #[test]
    fn the_empty_overlay_etag_namespace_stays_separate() {
        // `empty_highlight_tile` hashes no world, dimension or database into
        // its ETag: every empty tile at a coordinate is the same transparent
        // PNG, so they share one browser cache entry on purpose. Two fields
        // keep a tile that has something to draw out of that namespace, and
        // each is checked here on its own, because either alone is enough.
        let (z, x, y) = (-4, 1, 2);
        let stamp = 1_750_000_000_000;
        // 1. dir_hash. Empty tiles use 0; a drawn tile hashes the db path.
        for info in xaero_db::HL_PALETTE {
            let path = Path::new("world-map/Multiplayer_2b2t")
                .join(format!("XaeroPlus{}.db", info.pattern))
                .join("0")
                .join("ff3b30");
            let dir_hash = hash_path(&path);
            assert_ne!(dir_hash, 0, "{} lands in the empty namespace", info.label);
            assert_ne!(
                tile_etag(0, z, x, y, stamp),
                tile_etag(dir_hash, z, x, y, stamp),
                "{} shares an ETag with an empty tile of the same stamp",
                info.label
            );
        }
        // 2. The stamp. An empty tile carries the world-list version, which
        // starts at 1 and takes one step per rescan; a drawn tile carries a file mtime
        // in epoch-milliseconds. Reaching a real mtime would take ~1.7e12
        // rescans, and the other value an mtime can take — 0, for a file that
        // vanished under a cached handle — is below the epoch's floor.
        assert_ne!(tile_etag(0, z, x, y, 1), tile_etag(0, z, x, y, stamp));
        assert_ne!(tile_etag(0, z, x, y, 1), tile_etag(0, z, x, y, 0));
    }

    #[test]
    fn the_palette_the_viewer_gets_is_the_one_it_can_colour_and_sync() {
        let palette = hl_palette_json();
        assert_eq!(palette.len(), xaero_db::HL_PALETTE.len());
        for entry in &palette {
            // The viewer feeds `color` straight back as `?c=`, which
            // `parse_tint` reads — so the two have to agree on the format.
            assert!(parse_tint(Some(&entry.color)).is_some(), "{}", entry.color);
            // A client pages its finds by a watermark over `foundTime`, so a
            // module is syncable exactly when that column is a timestamp. The
            // two `highlights` tests hold SYNCABLE to that from both ends;
            // this is the flag the viewer actually reads.
            assert_eq!(
                entry.syncable, entry.is_timestamp,
                "{} advertises the wrong sync state",
                entry.label
            );
        }
        // LavaColumns is the one height-valued module, so it is the one the
        // viewer must not offer to sync.
        assert!(palette
            .iter()
            .any(|e| e.pattern == "LavaColumns" && !e.syncable && !e.is_timestamp));
        assert_eq!(
            palette.iter().filter(|e| e.syncable).count(),
            palette.len() - 1
        );
    }

    /// Sets a region file's mtime to `secs` past the epoch.
    fn stamp_file(path: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    /// `test_state` with a pyramid store under `dir`.
    fn store_state(roots: &[PathBuf], dir: &Path) -> Arc<AppState> {
        let mut st = Arc::into_inner(test_state(roots, dir)).unwrap();
        st.pyramid = Some(pyramid::PyramidStore::open(&dir.join("pyramid.db")).unwrap());
        Arc::new(st)
    }

    #[test]
    fn a_weakened_or_listed_validator_still_revalidates() {
        let etag = tile_etag(0xabc, 0, 3, 4, 1_750_000_000_000);
        assert!(etag.ends_with(&format!(".{}\"", pyramid::RENDER_ALGO_VERSION)));
        let inm = |v: &str| Some(v.to_string());
        assert!(inm_matches(&inm(&etag), &etag));
        assert!(inm_matches(&inm(&format!("W/{etag}")), &etag));
        assert!(inm_matches(&inm(&format!("\"other\", W/{etag}")), &etag));
        assert!(!inm_matches(&inm(&format!("W/W/{etag}")), &etag));
        assert!(!inm_matches(&inm("\"other\""), &etag));
        assert!(!inm_matches(&None, &etag));
    }

    #[test]
    fn ui_files_carry_validators_and_only_hashed_assets_are_immutable() {
        let none = header::HeaderMap::new();
        let index = serve_ui("index.html", &none);
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(index.headers()[header::CACHE_CONTROL], "no-cache");
        let etag = index.headers()[header::ETAG].clone();
        let mut revalidate = header::HeaderMap::new();
        revalidate.insert(header::IF_NONE_MATCH, etag.clone());
        let again = serve_ui("index.html", &revalidate);
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(again.headers()[header::ETAG], etag);

        let asset = WEBUI
            .get_dir("assets")
            .and_then(|d| d.files().next())
            .expect("webui/dist has no assets/");
        let resp = serve_ui(asset.path().to_str().unwrap(), &none);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        // A name the build no longer has falls back to index.html, which must
        // not be cached as if it were that hashed file.
        let gone = serve_ui("assets/index-00000000.js", &none);
        assert_eq!(gone.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(gone.headers()[header::ETAG], etag);
    }

    #[test]
    fn a_tile_keeps_its_etag_until_a_region_in_it_changes() {
        let dir = scratch("stamp");
        let layer = dir.join("world-map/Multiplayer_a/null/mw$default");
        mkdirs(&layer);
        // Undecodable files are holes, but indexed regions all the same.
        for (rx, rz) in [(0, 0), (1, 1), (100, 100)] {
            let path = layer.join(format!("{rx}_{rz}.zip"));
            std::fs::write(&path, b"x").unwrap();
            stamp_file(&path, 1_700_000_000);
        }
        let st = test_state(std::slice::from_ref(&dir), &dir);
        let map = surface(0);
        let fetch =
            |z: i32, inm: Option<String>| match tile_blocking(&st, map.clone(), z, 0, 0, inm)
                .unwrap()
            {
                TileResp::Full(_, etag) => (etag, false),
                TileResp::NotModified(etag) => (etag, true),
            };
        for (z, secs) in [
            (0, 1_700_000_100),
            (-3, 1_700_000_200),
            (-4, 1_700_000_300),
            (-5, 1_700_000_400),
        ] {
            let (first, _) = fetch(z, None);
            // A change elsewhere: the index is rebuilt under a new generation.
            stamp_file(&layer.join("100_100.zip"), secs);
            st.indexes.write().unwrap().clear();
            assert_eq!(fetch(z, Some(first.clone())), (first.clone(), true));
            // A change inside the tile.
            let inside = if z == 0 { "0_0.zip" } else { "1_1.zip" };
            stamp_file(&layer.join(inside), secs);
            st.indexes.write().unwrap().clear();
            let (second, not_modified) = fetch(z, Some(first.clone()));
            assert!(!not_modified && second != first, "z={z} kept {first}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_overlay_tile_joins_the_render_already_in_flight() {
        let dir = scratch("hl-flight");
        let world = dir.join("world-map/Multiplayer_a");
        mkdirs(&world.join("DIM-1/mw$default"));
        let db = "XaeroPlusPortals.db";
        rusqlite::Connection::open(world.join(db))
            .unwrap()
            .execute_batch(
                "CREATE TABLE metadata (id INTEGER PRIMARY KEY, version INTEGER);
                 INSERT INTO metadata VALUES (0, 2);
                 CREATE TABLE \"minecraft:the_nether\" (x INTEGER, z INTEGER,
                     foundTime INTEGER, PRIMARY KEY (x, z)) WITHOUT ROWID;
                 INSERT INTO \"minecraft:the_nether\" VALUES (1, 1, 1700000000000);",
            )
            .unwrap();
        let st = test_state(std::slice::from_ref(&dir), &dir);
        let render = || highlight_tile_blocking(&st, 0, db, 0, 0, 0, 0, None, None).unwrap();
        let TileResp::Full(Some(_), _) = render() else {
            panic!("the overlay drew nothing");
        };
        let key = st
            .tiles
            .lock()
            .unwrap()
            .inner
            .iter()
            .next()
            .unwrap()
            .0
            .clone();
        st.tiles.lock().unwrap().clear();
        // Another viewer's render of this tile is under way.
        let theirs: EncodedTile = Some(Arc::new(vec![42]));
        st.inflight.lock().unwrap().insert(
            key.clone(),
            Arc::new(TileSlot {
                done: Mutex::new(Some(Ok((theirs.clone(), key.stamp)))),
                ready: std::sync::Condvar::new(),
            }),
        );
        let TileResp::Full(tile, _) = render() else {
            panic!("no If-None-Match was sent");
        };
        assert_eq!(tile, theirs, "the overlay ran its own query");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_cold_thumb_tile_prefetches_and_the_memo_holds_until_ram_drops_something() {
        let dir = scratch("prefetch");
        let layer = dir.join("world-map/Multiplayer_a/null/mw$default");
        mkdirs(&layer);
        let regions: Vec<(i32, i32)> = (0..10)
            .flat_map(|rx| (0..8).map(move |rz| (rx, rz)))
            .collect();
        for &(rx, rz) in &regions {
            std::fs::write(layer.join(format!("{rx}_{rz}.zip")), b"x").unwrap();
        }
        let st = store_state(std::slice::from_ref(&dir), &dir);
        let map = surface(0);
        tile_blocking(&st, map.clone(), -4, 0, 0, None).unwrap();
        let store = st.pyramid.as_ref().unwrap();
        let (index, _, _) = get_index(&st, &map).unwrap();
        let sdir = store_dir(&index, &map);
        let landed = |rx: i32, rz: i32| {
            let mtime = index.entries[&(rx, rz)].mtime_ms;
            store.load_one(&sdir, rx, rz, mtime).is_some()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !regions.iter().all(|&(rx, rz)| landed(rx, rz)) {
            assert!(std::time::Instant::now() < deadline, "writes never landed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        // A restart: RAM is cold, the store is not. Eighty cold regions is
        // past PREFETCH_MIN, so the tile reads its bbox in one go.
        st.thumbs.lock().unwrap().clear();
        st.mips.lock().unwrap().clear();
        st.tiles.lock().unwrap().clear();
        st.prefetched.lock().unwrap().clear();
        tile_blocking(&st, map.clone(), -4, 0, 0, None).unwrap();
        let memo_key = (sdir.clone(), 0, 0, 16, true);
        let evictions = st.thumbs.lock().unwrap().evictions();
        assert_eq!(
            st.prefetched.lock().unwrap().get(&memo_key),
            Some(&evictions)
        );
        assert_eq!(
            st.thumbs.lock().unwrap().bytes(),
            regions.len() * (THUMB * THUMB * 4 + THUMB_ENTRY_OVERHEAD)
        );

        // A row the RAM tier never held, written behind its back: store
        // writes alone do not make the same bbox worth reading again...
        let (rx, rz) = (12, 0);
        std::fs::write(layer.join(format!("{rx}_{rz}.zip")), b"x").unwrap();
        st.indexes.write().unwrap().clear();
        let (index, _, _) = get_index(&st, &map).unwrap();
        let mtime = index.entries[&(rx, rz)].mtime_ms;
        store.put(pyramid::ThumbRow {
            dir: sdir.clone(),
            rx,
            rz,
            mtime_ms: mtime,
            t32: vec![7; THUMB * THUMB * 4],
            t8: vec![7; MIP * MIP * 4],
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while store.load_one(&sdir, rx, rz, mtime).is_none() {
            assert!(std::time::Instant::now() < deadline, "write never landed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let key = thumb_key(&map, rx, rz, mtime);
        prefetch_store(&st, &index, &map, 0, 0, 16, Tier::Thumb);
        assert!(st.thumbs.lock().unwrap().get(&key).is_none());
        // ...but once the tier has dropped something, it is.
        st.thumbs.lock().unwrap().clear();
        prefetch_store(&st, &index, &map, 0, 0, 16, Tier::Thumb);
        assert!(st.thumbs.lock().unwrap().get(&key).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_lru_counts_what_leaves_it() {
        let mut lru: ByteLru<u32, ()> = ByteLru::new(64, 8 << 20);
        lru.put(1, (), 10);
        lru.put(1, (), 20);
        assert_eq!(lru.evictions(), 0, "replacing a value is not an eviction");
        for k in 2..=64 {
            lru.put(k, (), 10);
        }
        assert_eq!(lru.evictions(), 0);
        lru.put(65, (), 10);
        assert_eq!(lru.evictions(), 1, "the entry cap evicted one");
        lru.put(66, (), 8 << 20);
        let after_budget = lru.evictions();
        assert!(after_budget > 2, "the byte budget evicted the rest");
        lru.clear();
        assert!(lru.evictions() > after_budget);
    }

    #[test]
    fn the_render_gate_admits_only_its_permits() {
        let gate = Arc::new(RenderGate::new(2));
        let first = gate.enter();
        let _second = gate.enter();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = {
            let gate = gate.clone();
            std::thread::spawn(move || {
                let _third = gate.enter();
                tx.send(()).unwrap();
            })
        };
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "a third render got in"
        );
        drop(first);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("a freed permit was not handed on");
        waiter.join().unwrap();
    }
}
