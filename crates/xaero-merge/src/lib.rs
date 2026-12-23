//! xaero-merge — merging two Xaero map-data roots.
//!
//! Semantics (per plan):
//! - Unit of merge = (world, dimension, multiworld, cave-layer).
//! - Non-conflicting region files are copied byte-for-byte, mtime preserved
//!   (under `compat`, a region saved by a newer game than the encoder targets
//!   is re-encoded as 7.8 instead, so every build can load the output).
//! - Same-coordinate conflicts are merged at TILE granularity: every tile of
//!   the preferred source (newer mtime by default) wins; tiles it lacks come
//!   from the other file. Output is re-encoded as 7.8 with fresh palettes and
//!   gets mtime = max(A, B).
//! - Derived caches (`cache*/`, `.xwmc`, `.outdated`, `.temp`) are never
//!   copied.
//! - XaeroPlus highlight DBs are merged oldest-foundTime-wins (xaero-db).
//! - Waypoint files are unioned record-wise; dimension_config MWName lines are
//!   unioned; other aux files: newer file wins.
//! - Sources are NEVER modified. Nothing is written unless `apply`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;
use serde::Serialize;
use xaero_core::naming::{is_cache_dir_name, parse_region_filename, Dimension};
use xaero_core::waypoints::{format_waypoint_line, parse_waypoints_file};
use xaero_scan::{
    discover_root, index_regions, layer_dir, loose_waypoint_files, RegionIndex, World,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Prefer {
    Mtime,
    A,
    B,
}

#[derive(Debug, Clone)]
pub struct MergeOptions {
    pub apply: bool,
    pub prefer: Prefer,
    /// Continue a merge that was interrupted: outputs already present are left
    /// alone instead of being rewritten, and OUT no longer has to be empty.
    ///
    /// A copied region is only trusted when its size matches the source, so a
    /// file truncated by the interruption is written again rather than kept.
    /// Merged conflict regions are written via a temporary file and renamed,
    /// so their mere presence already means they are complete.
    pub resume: bool,
    /// Only merge worlds whose id matches one of these (empty = all).
    pub servers: Vec<String>,
    /// Explicit world-id pairings "A-id=B-id".
    pub aliases: Vec<(String, String)>,
    /// Accept the built-in base-domain alias heuristic without confirmation.
    pub auto_alias: bool,
    /// Re-encode as 7.8 every region saved by a newer game than the encoder
    /// targets (8.x, written by the Minecraft 26.3 build) instead of copying
    /// it verbatim. An older build cannot read such a file: it moves it aside
    /// and shows the area as unexplored.
    pub compat: bool,
    /// Tick a one-line counter on stderr during the long passes.
    pub progress: bool,
}

impl Default for MergeOptions {
    fn default() -> Self {
        MergeOptions {
            apply: false,
            prefer: Prefer::Mtime,
            resume: false,
            servers: Vec::new(),
            aliases: Vec::new(),
            auto_alias: false,
            compat: false,
            progress: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UnitReport {
    pub world: String,
    pub dim: String,
    pub mw: String,
    pub cave: Option<i32>,
    pub only_a: usize,
    pub only_b: usize,
    pub conflicts: usize,
    /// One line per region that could not be merged as planned: either one
    /// side's file was kept as it stands, or the region is missing from OUT.
    pub merge_errors: Vec<String>,
    /// How many of the regions counted above did not reach OUT at all.
    pub missing: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct MergeReport {
    pub applied: bool,
    pub world_pairs: Vec<(String, String)>,
    pub only_worlds: Vec<String>,
    pub units: Vec<UnitReport>,
    pub aux_copied: usize,
    pub waypoint_files_merged: usize,
    pub dbs: Vec<xaero_db::merge::DbMergeReport>,
    pub suggested_aliases: Vec<(String, String)>,
    /// Things that changed the plan without losing data — a world that could
    /// not be paired because its partner was already taken, for instance.
    pub warnings: Vec<String>,
    /// Regions re-encoded as 7.8 under `compat` (in a dry run: that would be).
    pub transcoded: usize,
    /// Files and folders that could not be read from their source and are
    /// covered by no unit, one line each. They are missing from OUT.
    pub copy_errors: Vec<String>,
    /// Databases that could not be merged, one line each. OUT holds one
    /// side's copy of them, unmerged.
    pub db_errors: Vec<String>,
}

impl MergeReport {
    pub fn total_regions_out(&self) -> usize {
        self.units
            .iter()
            .map(|u| u.only_a + u.only_b + u.conflicts - u.missing)
            .sum()
    }
}

/// Merge roots A and B into a fresh output directory.
/// The output world id and folder conventions follow B (the "base" side).
pub fn merge_to_output(
    a_root: &Path,
    b_root: &Path,
    out: &Path,
    opts: &MergeOptions,
) -> Result<MergeReport, String> {
    let mut report = MergeReport {
        applied: opts.apply,
        ..Default::default()
    };

    // Sources are never written to, and the output must not sit inside (or
    // around) either of them: `fs::copy(x, x)` truncates x to nothing.
    let a_canon = a_root
        .canonicalize()
        .map_err(|e| format!("A root {}: {e}", a_root.display()))?;
    let b_canon = b_root
        .canonicalize()
        .map_err(|e| format!("B root {}: {e}", b_root.display()))?;
    if a_canon == b_canon {
        return Err(format!(
            "A and B are the same directory: {}",
            a_canon.display()
        ));
    }
    let out_canon = canonical_or_parent(out)
        .ok_or_else(|| format!("cannot resolve output path {}", out.display()))?;
    for (side, src) in [("A", &a_canon), ("B", &b_canon)] {
        if out_canon.starts_with(src) || src.starts_with(&out_canon) {
            return Err(format!(
                "output {} overlaps {side} root {} — sources are never written to",
                out.display(),
                src.display()
            ));
        }
    }
    // --resume exists precisely to continue into a half-written OUT, so the
    // empty-output guard would defeat it.
    if !opts.resume
        && out.exists()
        && out
            .read_dir()
            .map(|mut d| d.next().is_some())
            .unwrap_or(true)
    {
        return Err(format!(
            "output {} already exists and is not empty (pass --resume to continue an interrupted merge into it)",
            out.display()
        ));
    }

    let worlds_a = discover_root(a_root);
    let worlds_b = discover_root(b_root);
    if worlds_a.is_empty() {
        return Err(format!("no Xaero worlds found under {}", a_root.display()));
    }
    if worlds_b.is_empty() {
        return Err(format!("no Xaero worlds found under {}", b_root.display()));
    }

    // A misspelt id would otherwise leave that world out, or merge nothing at
    // all, and still call it a success.
    let ids = |worlds: &[World]| worlds.iter().map(|w| w.id.clone()).collect::<BTreeSet<_>>();
    let (ids_a, ids_b) = (ids(&worlds_a), ids(&worlds_b));
    if let Some(s) = opts
        .servers
        .iter()
        .find(|s| !ids_a.contains(*s) && !ids_b.contains(*s))
    {
        let known: Vec<&str> = ids_a.union(&ids_b).map(String::as_str).collect();
        return Err(format!(
            "no world is called {s:?} — these are: {}",
            known.join(", ")
        ));
    }
    for (x, y) in &opts.aliases {
        if !(ids_a.contains(x) && ids_b.contains(y) || ids_a.contains(y) && ids_b.contains(x)) {
            report.warnings.push(format!(
                "alias {x}={y} pairs nothing: one side has to have a world called {x} and the other one called {y}"
            ));
        }
    }

    let keep = |id: &str| opts.servers.is_empty() || opts.servers.iter().any(|s| s == id);

    // ---- pair worlds -------------------------------------------------------
    // Exact ids first, then explicit aliases, then the base-domain heuristic:
    // a B world pairs at most once, and the strongest claim on it wins
    // whatever order the directories come in. Two A worlds landing on one B
    // world would otherwise both write OUT/world-map/<B id>, the second run
    // straight over the first.
    let mut pairs: Vec<(&World, &World)> = Vec::new();
    let mut used_b: BTreeSet<usize> = BTreeSet::new();
    let mut paired_a: BTreeSet<usize> = BTreeSet::new();
    let aliased = |x: &str, y: &str| {
        opts.aliases
            .iter()
            .any(|(p, q)| (*p == x && *q == y) || (*p == y && *q == x))
    };
    for pass in 0..3 {
        for (ai, wa) in worlds_a.iter().enumerate() {
            if !keep(&wa.id) || paired_a.contains(&ai) {
                continue;
            }
            let mut matched: Option<usize> = None;
            for (i, wb) in worlds_b.iter().enumerate() {
                let hit = match pass {
                    0 => wb.id == wa.id,
                    1 => aliased(&wa.id, &wb.id),
                    _ => base_domain_match(&wa.id, &wb.id),
                };
                if !hit {
                    continue;
                }
                if used_b.contains(&i) {
                    let by = pairs
                        .iter()
                        .find(|(_, b)| b.id == wb.id)
                        .map(|(a, _)| a.id.clone())
                        .unwrap_or_default();
                    report.warnings.push(format!(
                        "{} (A) also matches {} (B), which is already paired with {} (A) — copied whole under its own name instead",
                        wa.id, wb.id, by
                    ));
                    break;
                }
                if pass == 2 && !opts.auto_alias {
                    report
                        .suggested_aliases
                        .push((wa.id.clone(), wb.id.clone()));
                    break;
                }
                matched = Some(i);
                break;
            }
            if let Some(i) = matched {
                used_b.insert(i);
                paired_a.insert(ai);
                pairs.push((wa, &worlds_b[i]));
                report
                    .world_pairs
                    .push((wa.id.clone(), worlds_b[i].id.clone()));
            }
        }
    }
    for (ai, wa) in worlds_a.iter().enumerate() {
        if keep(&wa.id) && !paired_a.contains(&ai) {
            report.only_worlds.push(format!("{} (A only)", wa.id));
        }
    }
    for (i, wb) in worlds_b.iter().enumerate() {
        if keep(&wb.id) && !used_b.contains(&i) {
            report.only_worlds.push(format!("{} (B only)", wb.id));
        }
    }

    // Two output worlds whose names differ only in case are one folder on
    // Windows and macOS, where the second would be written over the first.
    let mut out_ids: BTreeMap<String, &str> = BTreeMap::new();
    let only_a = worlds_a.iter().enumerate();
    let only_b = worlds_b.iter().enumerate();
    let copied_whole = only_a
        .filter(|(i, _)| !paired_a.contains(i))
        .chain(only_b.filter(|(i, _)| !used_b.contains(i)))
        .map(|(_, w)| w)
        .filter(|w| keep(&w.id));
    for w in pairs.iter().map(|(_, b)| *b).chain(copied_whole) {
        let Some(other) = out_ids.insert(w.id.to_lowercase(), &w.id) else {
            continue;
        };
        let clash = format!(
            "worlds {other} and {} differ only in upper and lower case, which is one folder on Windows and macOS",
            w.id
        );
        if cfg!(any(windows, target_os = "macos")) {
            return Err(format!(
                "{clash} — merge them with --alias \"{other}={}\", or merge one at a time with --server",
                w.id
            ));
        }
        report.warnings.push(format!(
            "{clash} — do not copy OUT there as it is; --alias \"{other}={}\" merges them",
            w.id
        ));
    }

    // ---- unpaired worlds: wholesale copy -----------------------------------
    for (ai, wa) in worlds_a.iter().enumerate() {
        if keep(&wa.id) && !paired_a.contains(&ai) {
            copy_world_tree(wa, out, opts, &mut report)?;
        }
    }
    for (i, wb) in worlds_b.iter().enumerate() {
        if keep(&wb.id) && !used_b.contains(&i) {
            copy_world_tree(wb, out, opts, &mut report)?;
        }
    }

    // ---- paired worlds: real merge ------------------------------------------
    for (wa, wb) in pairs {
        merge_world_pair(wa, wb, out, opts, &mut report)?;
    }
    Ok(report)
}

fn base_domain_match(a: &str, b: &str) -> bool {
    let strip = |s: &str| {
        s.strip_prefix("Multiplayer_")
            .unwrap_or(s)
            .trim_end_matches(".org")
            .trim_end_matches(".net")
            .trim_end_matches(".com")
            .to_ascii_lowercase()
    };
    a != b && strip(a) == strip(b)
}

// ---------------------------------------------------------------- fs utils --

fn mtime_of(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Canonical form of a path that may not exist yet: its nearest existing
/// ancestor resolved, the missing tail re-appended.
fn canonical_or_parent(p: &Path) -> Option<std::path::PathBuf> {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(p)
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return Some(out);
        }
        tail.push(cur.file_name()?.to_os_string());
        cur = cur.parent()?;
    }
}

fn copy_preserving_mtime(from: &Path, to: &Path) -> Result<(), String> {
    if let (Ok(f), Ok(t)) = (from.canonicalize(), to.canonicalize()) {
        if f == t {
            return Err(format!("refusing to copy {} onto itself", from.display()));
        }
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let tmp = tmp_sibling(to);
    let copied = std::fs::copy(from, &tmp)
        .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))
        // Before the stamp: Windows will not date a read-only file.
        .and_then(|_| xaero_db::make_writable(&tmp))
        .and_then(|_| carry_mtime(from, &tmp))
        .and_then(|_| {
            std::fs::rename(&tmp, to).map_err(|e| format!("write {}: {e}", to.display()))
        });
    if copied.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    copied
}

/// Where a file is written before it is renamed to `path`. The name is one
/// every scan skips (`is_transient_artifact`).
fn tmp_sibling(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp-xt");
    PathBuf::from(tmp)
}

/// Stamps `to` with the mtime of `from`. mtime is the merge's only recency
/// signal; a copy that lost it would win every later tiebreak, so failing to
/// carry it over is a failure.
fn carry_mtime(from: &Path, to: &Path) -> Result<(), String> {
    let t = std::fs::metadata(from)
        .and_then(|md| md.modified())
        .map_err(|e| format!("mtime of {}: {e}", from.display()))?;
    filetime::set_file_mtime(to, filetime::FileTime::from_system_time(t))
        .map_err(|e| format!("set mtime {}: {e}", to.display()))
}

/// `copy_preserving_mtime`, but on a resumed run an output that is already
/// there at the right size is left untouched.
fn copy_unless_present(from: &Path, to: &Path, resume: bool) -> Result<(), String> {
    if resume {
        if let (Ok(dst), Ok(src)) = (std::fs::metadata(to), std::fs::metadata(from)) {
            if dst.len() == src.len() {
                // Whole, but the run may have been stopped between the copy
                // and its stamp, which leaves the file dated "now".
                if dst.modified().ok() != src.modified().ok() {
                    carry_mtime(from, to)?;
                }
                return Ok(());
            }
        }
    }
    copy_preserving_mtime(from, to)
}

/// `copy_preserving_mtime` for a SQLite database, which is more than its main
/// file: see [`xaero_db::snapshot_db`].
fn snapshot_db_preserving_mtime(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    xaero_db::snapshot_db(from, to)?;
    carry_mtime(from, to)
}

fn set_mtime_ms(path: &Path, ms: u64) -> Result<(), String> {
    let ft =
        filetime::FileTime::from_unix_time((ms / 1000) as i64, ((ms % 1000) * 1_000_000) as u32);
    filetime::set_file_mtime(path, ft).map_err(|e| format!("set mtime {}: {e}", path.display()))
}

/// Writes `bytes` as `path` through a temporary sibling: written, fsynced,
/// stamped, then renamed. A name that exists is therefore a whole file with
/// its final mtime, even across a power cut — which is what `resume` relies
/// on when it trusts an output for being there.
fn write_atomic(path: &Path, bytes: &[u8], mtime_ms: u64) -> Result<(), String> {
    let tmp = tmp_sibling(path);
    let written = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(bytes)?;
            f.sync_all()
        })
        .map_err(|e| format!("write {}: {e}", path.display()))
        .and_then(|_| set_mtime_ms(&tmp, mtime_ms))
        .and_then(|_| {
            std::fs::rename(&tmp, path).map_err(|e| format!("write {}: {e}", path.display()))
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// True when `p` cannot be read from start to end. After a failed copy this
/// tells a bad source file — which the run can step over — from a destination
/// that cannot be written, which would fail every file after it as well.
fn source_unreadable(p: &Path) -> bool {
    std::fs::File::open(p)
        .and_then(|mut f| std::io::copy(&mut f, &mut std::io::sink()))
        .is_err()
}

/// Directory test that follows symlinks, like the scanner's: a dimension or
/// multiworld folder may be an archive linked into the game's tree.
fn is_dir_entry(ft: std::fs::FileType, path: &Path) -> bool {
    ft.is_dir() || (ft.is_symlink() && path.is_dir())
}

/// Where a whole-tree copy goes next: the directory entry `path`, met while
/// reading the folder at the end of `chain` (the canonical folders from the
/// walk's root down to it), with the chain to enter it under — or None. The
/// walk follows links, so it cuts those that would hold the tree again: a
/// folder already on the chain (a link back up), or, for a link, the root or
/// anything above it. Any other folder is entered, so a second name for one
/// (`DIM0 -> null`) is copied under both, whichever the folder lists first.
/// One that cannot be resolved is entered: reading it reports what is wrong.
fn enter_dir(path: &Path, ft: std::fs::FileType, chain: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if chain.contains(&canon) || (ft.is_symlink() && chain[0].starts_with(&canon)) {
        return None;
    }
    let mut next = chain.to_vec();
    next.push(canon);
    Some(next)
}

/// The first entry of a whole-tree walk's stack: `root` with its own chain.
fn walk_root(root: &Path) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    vec![(root.to_path_buf(), vec![canon])]
}

/// The file names XaeroPlus gives its databases — the same test the scanner
/// lists them by.
fn is_xaeroplus_db(name: &str) -> bool {
    name.starts_with("XaeroPlus") && name.ends_with(".db")
}

/// A one-line stderr counter for the long passes, in the shape of the CLI's
/// own region sweeps: a million-region layer takes minutes, and silence reads
/// as a hang. `total` is `None` where the files are counted as they are met.
struct Ticker<'a> {
    on: bool,
    label: &'a str,
    total: Option<usize>,
    done: AtomicUsize,
}

impl<'a> Ticker<'a> {
    fn new(on: bool, label: &'a str, total: Option<usize>) -> Self {
        Ticker {
            on,
            label,
            total,
            done: AtomicUsize::new(0),
        }
    }

    fn shown(&self) -> bool {
        self.on && self.total.is_none_or(|t| t > 8192)
    }

    fn tick(&self) {
        if !self.shown() {
            return;
        }
        let n = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        if !n.is_multiple_of(4096) {
            return;
        }
        match self.total {
            Some(total) => eprint!("\r{:78}\r{}: {n} / {total} regions", "", self.label),
            None => eprint!("\r{:78}\r{}: {n} files", "", self.label),
        }
    }

    /// Wipes the counter line, so whatever is printed next starts clean.
    fn clear(&self) {
        if self.shown() && self.done.load(Ordering::Relaxed) >= 4096 {
            eprint!("\r{:78}\r", "");
        }
    }
}

/// `bytes` — a region file — re-encoded as a 7.8 container, or `None` when
/// the region does not read whole: then only the file as it stands holds
/// everything it has, and re-encoding would write out less.
fn reencode_region(bytes: &[u8]) -> Option<Vec<u8>> {
    let stream = xaero_core::read_region_container(bytes).ok()?;
    let dec = xaero_core::decode_region(&stream).ok()?;
    if dec.truncated || dec.trailing != 0 {
        return None;
    }
    let encoded = xaero_core::encode_region(&dec);
    xaero_core::check_encoded(&dec, &encoded).ok()?;
    xaero_core::write_region_container(&encoded).ok()
}

/// Puts a region that needs no merging into `out_dir`: a byte-for-byte copy,
/// or — under `compat`, for a save newer than the encoder writes — its 7.8
/// re-encoding. Returns whether it was (in a dry run: would be) re-encoded. A
/// dry run writes nothing, and reads the file only when `compat` has to know
/// what version it is — from the header alone, so it counts by version.
fn place_region(
    from: &Path,
    out_dir: &Path,
    rx: i32,
    rz: i32,
    opts: &MergeOptions,
) -> Result<bool, String> {
    let verbatim = || -> Result<bool, String> {
        if opts.apply {
            copy_unless_present(from, &out_dir.join(from.file_name().unwrap()), opts.resume)?;
        }
        Ok(false)
    };
    if !opts.compat {
        return verbatim();
    }
    let bytes = std::fs::read(from).map_err(|e| format!("read {}: {e}", from.display()))?;
    let newer =
        xaero_core::peek_region_version(&bytes).is_ok_and(|v| v.major > xaero_core::WRITE_MAJOR);
    if !newer {
        return verbatim();
    }
    if !opts.apply {
        return Ok(true);
    }
    let Some(container) = reencode_region(&bytes) else {
        return verbatim();
    };
    let out_path = out_dir.join(format!("{rx}_{rz}.zip"));
    // The run being resumed may not have had `compat`, and then left a plain
    // copy here: the 8.x original, or part of it.
    let ours = || {
        std::fs::read(&out_path).is_ok_and(|b| {
            xaero_core::peek_region_version(&b).is_ok_and(|v| v.major <= xaero_core::WRITE_MAJOR)
        })
    };
    if !(opts.resume && ours()) {
        let mtime = std::fs::metadata(from)
            .and_then(|md| md.modified())
            .map_err(|e| format!("mtime of {}: {e}", from.display()))?
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        std::fs::create_dir_all(out_dir)
            .map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
        write_atomic(&out_path, &container, mtime)?;
    }
    Ok(true)
}

/// Copies one world tree (minus caches, temp files and the mod's own backups)
/// into OUT. Used for worlds that exist on one side only.
///
/// A world may legitimately have no world-map data at all — a minimap-only
/// instance still carries waypoints, and dropping it here would silently lose
/// them.
fn copy_world_tree(
    w: &World,
    out: &Path,
    opts: &MergeOptions,
    report: &mut MergeReport,
) -> Result<(), String> {
    if let Some(wm) = &w.world_map_path {
        copy_world_map_tree(wm, &out.join("world-map").join(&w.id), opts, report)?;
    }
    if let Some(mm) = &w.minimap_path {
        copy_minimap_tree(mm, &out.join("minimap").join(&w.id), opts, report)?;
    }
    Ok(())
}

/// Books the outcome of copying one file of a world that is copied whole. A
/// file its source will not give back is reported and stepped over — one bad
/// file must not hold up every other, nor block a resume for good — while a
/// destination that cannot be written fails them all, and stops the run.
fn note_copy(
    copied: Result<(), String>,
    from: &Path,
    report: &mut MergeReport,
) -> Result<(), String> {
    match copied {
        Ok(()) => report.aux_copied += 1,
        Err(e) if source_unreadable(from) => report.copy_errors.push(e),
        Err(e) => return Err(e),
    }
    Ok(())
}

/// The world-map half of a world, copied whole into `dst_world`.
fn copy_world_map_tree(
    wm: &Path,
    dst_world: &Path,
    opts: &MergeOptions,
    report: &mut MergeReport,
) -> Result<(), String> {
    // A dry run shows the counter only under `compat`, which reads regions.
    let verb = if opts.apply { "copying" } else { "reading" };
    let label = format!("{verb} {}", wm.display());
    let ticker = Ticker::new(opts.progress, &label, None);
    let mut stack = walk_root(wm);
    while let Some((dir, chain)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                report
                    .copy_errors
                    .push(format!("folder {}: {e}", dir.display()));
                continue;
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if is_dir_entry(ft, &path) {
                // Caches are derived, and the mod's own snapshots
                // (`<version>_backup_<n>/`, `XaeroPlus-db-backups/`) are
                // superseded copies — on a real archive the DB backups
                // alone run to tens of gigabytes.
                if is_cache_dir_name(&name)
                    || name == xaero_core::naming::DB_BACKUP_DIR
                    || xaero_core::naming::parse_backup_dir_name(&name).is_some()
                {
                    continue;
                }
                if let Some(next) = enter_dir(&path, ft, &chain) {
                    stack.push((path, next));
                }
            } else if !xaero_core::naming::is_transient_artifact(&name) {
                let to = dst_world.join(path.strip_prefix(wm).unwrap());
                let copied = if let Some((rx, rz, _)) = parse_region_filename(&name) {
                    place_region(&path, to.parent().unwrap(), rx, rz, opts)
                        .map(|reencoded| report.transcoded += usize::from(reencoded))
                } else if !opts.apply {
                    Ok(())
                } else if is_xaeroplus_db(&name) {
                    // A plain copy that is already there is only trusted
                    // while the source has nothing waiting in its WAL.
                    match snapshot_db_unless_present(&path, &to, opts.resume) {
                        // SQLite refuses a damaged page, or a WAL it cannot
                        // map, where the file's bytes still copy: the paired
                        // path keeps a side for the same failure.
                        Err(e) if !source_unreadable(&path) => {
                            report.db_errors.push(format!(
                                "db {}: {e} — copied its main file as it is, without any rows still in its WAL",
                                path.display()
                            ));
                            copy_unless_present(&path, &to, opts.resume)
                        }
                        snapshot => snapshot,
                    }
                } else {
                    copy_unless_present(&path, &to, opts.resume)
                };
                note_copy(copied, &path, report)?;
                ticker.tick();
            }
        }
    }
    ticker.clear();
    Ok(())
}

/// `snapshot_db_preserving_mtime`, but on a resumed run a copy that is already
/// there at the right size is left untouched — unless the source has rows
/// waiting in its WAL, in which case the snapshot is not a copy of the main
/// file and its size proves nothing.
fn snapshot_db_unless_present(from: &Path, to: &Path, resume: bool) -> Result<(), String> {
    if resume && !xaero_db::has_wal_rows(from) {
        if let (Ok(dst), Ok(src)) = (std::fs::metadata(to), std::fs::metadata(from)) {
            if dst.len() == src.len() {
                // As in `copy_unless_present`: stopped between copy and stamp.
                if dst.modified().ok() != src.modified().ok() {
                    carry_mtime(from, to)?;
                }
                return Ok(());
            }
        }
    }
    snapshot_db_preserving_mtime(from, to)
}

/// The minimap half of a world (waypoints + config), copied whole into `dst_mm`.
fn copy_minimap_tree(
    mm: &Path,
    dst_mm: &Path,
    opts: &MergeOptions,
    report: &mut MergeReport,
) -> Result<(), String> {
    let mut stack = walk_root(mm);
    while let Some((dir, chain)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                report
                    .copy_errors
                    .push(format!("folder {}: {e}", dir.display()));
                continue;
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if is_dir_entry(ft, &path) {
                if xaero_core::naming::is_minimap_backup_dir_name(&name) {
                    continue;
                }
                if let Some(next) = enter_dir(&path, ft, &chain) {
                    stack.push((path, next));
                }
            } else if !xaero_core::naming::is_transient_artifact(&name) {
                let rel = path.strip_prefix(mm).unwrap();
                let copied = if opts.apply {
                    copy_unless_present(&path, &dst_mm.join(rel), opts.resume)
                } else {
                    Ok(())
                };
                note_copy(copied, &path, report)?;
            }
        }
    }
    Ok(())
}

// ----------------------------------------------------------- world pairing --

/// One mergeable map layer with its source dirs on each side.
struct LayerUnit {
    dim_a: Option<String>, // original folder names per side
    dim_b: Option<String>,
    mw: String,
    cave: Option<i32>,
}

fn merge_world_pair(
    wa: &World,
    wb: &World,
    out: &Path,
    opts: &MergeOptions,
    report: &mut MergeReport,
) -> Result<(), String> {
    let out_world = out.join("world-map").join(&wb.id);
    match (&wa.world_map_path, &wb.world_map_path) {
        (Some(wma), Some(wmb)) => {
            merge_world_map_pair(wa, wb, wma, wmb, &out_world, opts, report)?;
        }
        // Map data on one side only: nothing to merge, so it is copied whole
        // under the output's (B's) world id. The minimap halves below are
        // still unioned — a minimap-only instance carries waypoints, and two
        // wholesale copies would keep only the second side's.
        (Some(wm), None) | (None, Some(wm)) => {
            copy_world_map_tree(wm, &out_world, opts, report)?;
        }
        (None, None) => {}
    }

    // Minimap waypoints: union per dim%/file.
    // Files of the layout before dimension folders sit in the world folder
    // itself, and are unioned there: the mod still loads them.
    let files_of = |w: &World| -> Vec<(String, PathBuf)> {
        let loose = w.minimap_path.as_deref().map(loose_waypoint_files);
        let loose = loose.unwrap_or_default().into_iter();
        let mut files = w.waypoint_files.clone();
        files.extend(loose.map(|p| (String::new(), p)));
        files
    };
    let (files_a, files_b) = (files_of(wa), files_of(wb));
    let mut wp_keys: BTreeSet<(String, String)> = BTreeSet::new();
    for files in [&files_a, &files_b] {
        for (dim, path) in files {
            wp_keys.insert((
                dim.clone(),
                path.file_name().unwrap().to_string_lossy().to_string(),
            ));
        }
    }
    for (dim, file) in &wp_keys {
        let find = |files: &[(String, PathBuf)]| {
            files
                .iter()
                .find(|(d, p)| d == dim && p.file_name().unwrap().to_string_lossy() == *file)
                .map(|(_, p)| p.clone())
        };
        let pa = find(&files_a);
        let pb = find(&files_b);
        let merged = merge_waypoint_files(pa.as_deref(), pb.as_deref(), report)?;
        if let Some(text) = merged {
            report.waypoint_files_merged += 1;
            if opts.apply {
                let to = out.join("minimap").join(&wb.id).join(dim).join(file);
                std::fs::create_dir_all(to.parent().unwrap()).map_err(|e| e.to_string())?;
                std::fs::write(&to, text).map_err(|e| e.to_string())?;
            }
        }
    }
    // Minimap config.txt: newer wins.
    if let (Some(mma), Some(mmb)) = (&wa.minimap_path, &wb.minimap_path) {
        let ca = mma.join("config.txt");
        let cb = mmb.join("config.txt");
        let newest = if mtime_of(&ca) >= mtime_of(&cb) {
            &ca
        } else {
            &cb
        };
        if newest.is_file() {
            report.aux_copied += 1;
            if opts.apply {
                copy_preserving_mtime(
                    newest,
                    &out.join("minimap").join(&wb.id).join("config.txt"),
                )?;
            }
        }
    } else if let Some(mm) = wa.minimap_path.as_ref().or(wb.minimap_path.as_ref()) {
        let c = mm.join("config.txt");
        if c.is_file() {
            report.aux_copied += 1;
            if opts.apply {
                copy_preserving_mtime(&c, &out.join("minimap").join(&wb.id).join("config.txt"))?;
            }
        }
    }
    Ok(())
}

/// The world-map halves of a paired world: per-layer region merge, then the
/// aux files and XaeroPlus databases that sit beside the dimension folders.
fn merge_world_map_pair(
    wa: &World,
    wb: &World,
    wma: &Path,
    wmb: &Path,
    out_world: &Path,
    opts: &MergeOptions,
    report: &mut MergeReport,
) -> Result<(), String> {
    for (world, dir, side) in [(wa, wma, "A"), (wb, wmb, "B")] {
        check_world_folders(world, dir, side, report)?;
    }

    // Canonical dimension key: resource key when parseable, else raw folder.
    let dim_key = |folder: &str| {
        Dimension::from_worldmap_folder(folder)
            .map(|d| d.resource_key())
            .unwrap_or_else(|| folder.to_string())
    };

    // Collect layer units across both sides.
    let mut units: BTreeMap<(String, String, Option<i32>), LayerUnit> = BTreeMap::new();
    for (world, side) in [(wa, 'a'), (wb, 'b')] {
        for dim in &world.dims {
            let key_dim = dim_key(&dim.folder);
            for mw in &dim.multiworlds {
                let mut layers: Vec<Option<i32>> = vec![None];
                layers.extend(mw.cave_layers.iter().map(|n| Some(*n)));
                for cave in layers {
                    let unit = units
                        .entry((key_dim.clone(), mw.id.clone(), cave))
                        .or_insert_with(|| LayerUnit {
                            dim_a: None,
                            dim_b: None,
                            mw: mw.id.clone(),
                            cave,
                        });
                    let slot = if side == 'a' {
                        &mut unit.dim_a
                    } else {
                        &mut unit.dim_b
                    };
                    // `null/` and `DIM0/` are the same dimension under two
                    // XaeroPlus settings; one side holding both cannot be
                    // merged as a pair without silently dropping one.
                    if let Some(prev) = slot.as_deref() {
                        if prev != dim.folder {
                            return Err(format!(
                                "world {}: side {} has both {prev}/ and {}/ for the same dimension — merge those two folders first",
                                world.id,
                                side.to_ascii_uppercase(),
                                dim.folder
                            ));
                        }
                    }
                    *slot = Some(dim.folder.clone());
                }
            }
        }
    }

    // One output folder per dimension — B's name for it, else A's. Picked per
    // layer, a cave layer only A has would land in `null/` beside a surface in
    // `DIM0/`, and the game reads just one of the two.
    let mut out_folder: BTreeMap<String, &str> = BTreeMap::new();
    for dim in wb.dims.iter().chain(&wa.dims) {
        out_folder
            .entry(dim_key(&dim.folder))
            .or_insert(&dim.folder);
    }

    // Multiworld ids that hold regions, per dimension and side.
    let mut mw_in_use: BTreeMap<&str, [BTreeSet<&str>; 2]> = BTreeMap::new();
    for ((key_dim, _, _), unit) in &units {
        let dir_a = unit
            .dim_a
            .as_ref()
            .map(|d| layer_dir(wma, d, &unit.mw, unit.cave));
        let dir_b = unit
            .dim_b
            .as_ref()
            .map(|d| layer_dir(wmb, d, &unit.mw, unit.cave));
        // An unreadable layer must fail the run: an empty index would quietly
        // file every region on that side as only-other-side.
        let index = |d: Option<&Path>| -> Result<RegionIndex, String> {
            match d {
                Some(d) => index_regions(d).map_err(|e| format!("index {}: {e}", d.display())),
                None => Ok(RegionIndex::default()),
            }
        };
        let idx_a = index(dir_a.as_deref())?;
        let idx_b = index(dir_b.as_deref())?;
        for (side, idx) in [&idx_a, &idx_b].into_iter().enumerate() {
            if !idx.entries.is_empty() {
                mw_in_use.entry(key_dim.as_str()).or_default()[side].insert(unit.mw.as_str());
            }
        }
        let out_dim_folder = out_folder[key_dim].to_string();
        let out_dir = layer_dir(out_world, &out_dim_folder, &unit.mw, unit.cave);

        let mut ur = UnitReport {
            world: wb.id.clone(),
            dim: out_dim_folder.clone(),
            mw: unit.mw.clone(),
            cave: unit.cave,
            only_a: 0,
            only_b: 0,
            conflicts: 0,
            merge_errors: Vec::new(),
            missing: 0,
        };
        let label = match unit.cave {
            None => format!("{}/{}/{}", ur.world, ur.dim, ur.mw),
            Some(n) => format!("{}/{}/{} cave:{n}", ur.world, ur.dim, ur.mw),
        };
        let only_b = idx_b
            .entries
            .keys()
            .filter(|c| !idx_a.entries.contains_key(c))
            .count();
        let ticker = Ticker::new(opts.progress, &label, Some(idx_a.entries.len() + only_b));

        let mut conflicts: Vec<(i32, i32)> = Vec::new();
        for &coord in idx_a.entries.keys() {
            if idx_b.entries.contains_key(&coord) {
                conflicts.push(coord);
            } else {
                ur.only_a += 1;
                place_one_side(&idx_a, coord, &out_dir, opts, &mut ur, report)?;
                ticker.tick();
            }
        }
        for &coord in idx_b.entries.keys() {
            if !idx_a.entries.contains_key(&coord) {
                ur.only_b += 1;
                place_one_side(&idx_b, coord, &out_dir, opts, &mut ur, report)?;
                ticker.tick();
            }
        }
        ur.conflicts = conflicts.len();

        if opts.apply && !conflicts.is_empty() {
            std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
            let transcoded = AtomicUsize::new(0);
            let outcomes: Vec<Result<Option<String>, String>> = conflicts
                .par_iter()
                .map(|&(rx, rz)| {
                    let outcome =
                        merge_one_conflict(&idx_a, &idx_b, rx, rz, &out_dir, opts, &transcoded);
                    ticker.tick();
                    outcome
                })
                .collect();
            report.transcoded += transcoded.into_inner();
            for outcome in outcomes {
                match outcome {
                    Ok(None) => {}
                    Ok(Some(kept)) => ur.merge_errors.push(kept),
                    Err(e) => {
                        ur.merge_errors.push(e);
                        ur.missing += 1;
                    }
                }
            }
        }
        ticker.clear();
        report.units.push(ur);
    }
    // One world, one dimension, one map on each side — but filed under two
    // multiworld ids. Units are keyed by that id, so nothing pairs up: both
    // folders reach OUT and the game shows whichever matches its own id. A
    // second, empty folder on one side is a different map and stays quiet.
    for (dim, [a, b]) in &mw_in_use {
        if let (Some(mw_a), Some(mw_b), 1, 1) = (a.first(), b.first(), a.len(), b.len()) {
            if mw_a != mw_b {
                report.warnings.push(format!(
                    "{}: {dim} is in {mw_a}/ on A and in {mw_b}/ on B — different multiworld ids, so the two are kept side by side as separate maps, not merged; the game shows the one matching its own id",
                    wb.id
                ));
            }
        }
    }

    // ---- aux files ---------------------------------------------------------
    if opts.apply {
        std::fs::create_dir_all(out_world).map_err(|e| e.to_string())?;
    }
    // dimension_config.txt: union MWName lines, newer file wins for scalars.
    for (key, dim_folder) in &out_folder {
        let mut configs: Vec<PathBuf> = Vec::new();
        for (w, dir) in [(wa, wma), (wb, wmb)] {
            for d in w.dims.iter().filter(|d| dim_key(&d.folder) == *key) {
                configs.push(dir.join(&d.folder).join("dimension_config.txt"));
            }
        }
        let merged = merge_dimension_config(&configs, report);
        if let Some(text) = merged {
            report.aux_copied += 1;
            if opts.apply {
                let to = out_world.join(dim_folder).join("dimension_config.txt");
                std::fs::create_dir_all(to.parent().unwrap()).map_err(|e| e.to_string())?;
                std::fs::write(&to, text).map_err(|e| e.to_string())?;
            }
        }
    }
    // server_config.txt: newer wins.
    let sa = wma.join("server_config.txt");
    let sb = wmb.join("server_config.txt");
    let newest = if mtime_of(&sa) >= mtime_of(&sb) {
        &sa
    } else {
        &sb
    };
    if newest.is_file() {
        report.aux_copied += 1;
        if opts.apply {
            copy_preserving_mtime(newest, &out_world.join("server_config.txt"))?;
        }
    }

    // XaeroPlus DBs: newer file becomes the base, other side merged in.
    let mut db_names: BTreeSet<String> = BTreeSet::new();
    db_names.extend(wa.databases.iter().cloned());
    db_names.extend(wb.databases.iter().cloned());
    for db in &db_names {
        let pa = wma.join(db);
        let pb = wmb.join(db);
        let a_is_base = mtime_of(&pa) >= mtime_of(&pb);
        let (base, other) = if a_is_base { (&pa, &pb) } else { (&pb, &pa) };
        if !base.is_file() {
            continue;
        }
        let dest = out_world.join(db);
        if xaero_db::drawing::is_drawing_db(db) {
            report.aux_copied += 1;
        }
        if opts.progress {
            eprint!("\r{:78}\rmerging {db}", "");
        }
        match merge_db_pair(db, base, other, &dest, opts.apply) {
            Ok(Some(dbr)) => report.dbs.push(dbr),
            Ok(None) => {}
            // One database that will not open must not take the other nine,
            // and the regions already written, down with it.
            Err(e) => {
                let kept = if opts.apply {
                    let (base_side, other_side) = if a_is_base { ("A", "B") } else { ("B", "A") };
                    match keep_readable_db(&[(base_side, base), (other_side, other)], &dest) {
                        Some(side) => format!(" — kept {side}'s copy, unmerged"),
                        None => " — OUT has no usable copy of it".to_string(),
                    }
                } else {
                    String::new()
                };
                report.db_errors.push(format!("db {db}: {e}{kept}"));
            }
        }
    }
    if opts.progress && !db_names.is_empty() {
        eprint!("\r{:78}\r", "");
    }
    Ok(())
}

/// Looks for map folders of a paired world that the scan left out. It skips
/// what it cannot list, and a merge planned without a folder drops its regions
/// without a word: one that cannot be read stops the run, as an unreadable
/// layer does, and one it does not know as a dimension is named.
fn check_world_folders(
    world: &World,
    dir: &Path,
    side: &str,
    report: &mut MergeReport,
) -> Result<(), String> {
    let list = |p: &Path| std::fs::read_dir(p).map_err(|e| format!("folder {}: {e}", p.display()));
    for entry in list(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if !entry.file_type().is_ok_and(|ft| is_dir_entry(ft, &path)) {
            continue;
        }
        if let Some(dim) = world.dims.iter().find(|d| d.folder == name) {
            list(&path)?;
            for mw in &dim.multiworlds {
                let caves = path.join(&mw.id).join("caves");
                if caves.is_dir() {
                    list(&caves)?;
                }
            }
        } else if !is_cache_dir_name(&name)
            && name != xaero_core::naming::DB_BACKUP_DIR
            && xaero_core::naming::parse_backup_dir_name(&name).is_none()
        {
            report.warnings.push(format!(
                "{} ({side}): folder {name}/ is not a dimension known here and was left out of OUT — copy it over by hand if it is one",
                world.id
            ));
        }
    }
    Ok(())
}

/// One region only one side has: placed in OUT, or reported and stepped over
/// when its source cannot be read (see [`note_copy`] for where that line is
/// drawn).
fn place_one_side(
    idx: &RegionIndex,
    (rx, rz): (i32, i32),
    out_dir: &Path,
    opts: &MergeOptions,
    ur: &mut UnitReport,
    report: &mut MergeReport,
) -> Result<(), String> {
    if !opts.apply && !opts.compat {
        return Ok(());
    }
    let from = idx.region_path(rx, rz).unwrap();
    match place_region(&from, out_dir, rx, rz, opts) {
        Ok(reencoded) => report.transcoded += usize::from(reencoded),
        Err(e) if source_unreadable(&from) => {
            ur.merge_errors.push(e);
            ur.missing += 1;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// One XaeroPlus database of a paired world: `base` is copied to `dest` and
/// `other`, if that side has the database too, is merged into the copy. A dry
/// run counts against `base` in place and writes nothing.
///
/// Drawing DBs have their own schema (highlights/lines/texts/ellipses per
/// dimension) and merger; taking only the newer file would throw away
/// whatever the other side had drawn.
fn merge_db_pair(
    db: &str,
    base: &Path,
    other: &Path,
    dest: &Path,
    apply: bool,
) -> Result<Option<xaero_db::merge::DbMergeReport>, String> {
    if apply {
        snapshot_db_preserving_mtime(base, dest)?;
    }
    if !other.is_file() {
        return Ok(None);
    }
    let target = if apply { dest } else { base };
    let sources = [other];
    if xaero_db::drawing::is_drawing_db(db) {
        xaero_db::drawing::merge_into(target, &sources, apply).map(|dr| Some(dr.into()))
    } else {
        xaero_db::merge::merge_into(target, &sources, apply).map(Some)
    }
}

/// After a failed database merge: replaces whatever the attempt left at
/// `dest` with a clean copy of the first side that passes SQLite's own check
/// — opening is not enough, a damaged page that made the merge fail still
/// opens — or, when neither does, of the first that opens, and says which one
/// that was.
fn keep_readable_db<'a>(sides: &[(&'a str, &Path)], dest: &Path) -> Option<&'a str> {
    let keep = |usable: &dyn Fn(&Path) -> bool| {
        sides.iter().find_map(|&(side, path)| {
            (path.is_file() && usable(path) && snapshot_db_preserving_mtime(path, dest).is_ok())
                .then_some(side)
        })
    };
    keep(&|p| xaero_db::is_intact(p)).or_else(|| keep(&|p| xaero_db::open_readonly(p).is_ok()))
}

/// Merges the two files of one coordinate into `out_dir`.
///
/// `Ok(None)`: merged. `Ok(Some(line))`: it could not be merged and one
/// side's file was kept exactly as it stands (under `compat`, re-encoded when
/// it is newer than 7.8, counted in `transcoded`) — the line says which and
/// why. `Err`: nothing reached OUT for this coordinate.
fn merge_one_conflict(
    idx_a: &RegionIndex,
    idx_b: &RegionIndex,
    rx: i32,
    rz: i32,
    out_dir: &Path,
    opts: &MergeOptions,
    transcoded: &AtomicUsize,
) -> Result<Option<String>, String> {
    let pa = idx_a.region_path(rx, rz).unwrap();
    let pb = idx_b.region_path(rx, rz).unwrap();
    let ma = idx_a.entries[&(rx, rz)].mtime_ms;
    let mb = idx_b.entries[&(rx, rz)].mtime_ms;
    let a_primary = match opts.prefer {
        Prefer::A => true,
        Prefer::B => false,
        Prefer::Mtime => ma >= mb,
    };
    let out_path = out_dir.join(format!("{rx}_{rz}.zip"));
    // Every output of this function is written to a temporary file and
    // renamed, so one that is present is whole: decoding both sides again
    // would be wasted work. A kept file carries its source's own name, which
    // may be the bare `.xaero` form.
    if opts.resume && (out_path.exists() || out_dir.join(format!("{rx}_{rz}.xaero")).exists()) {
        return Ok(None);
    }
    let ctx = |p: &Path, e: String| format!("{}: {e}", p.display());
    let load = |p: &Path| -> Result<xaero_core::DecodedRegion, String> {
        let bytes = std::fs::read(p).map_err(|e| ctx(p, e.to_string()))?;
        // Anything that is not a zip is read as a bare stream, and a bare
        // stream that does not open with the 0xFF marker as a pre-versioned
        // save — which is how a `.zip` a power cut filled with NULs comes to
        // "decode", as junk tiles that then replace the good side's. The game
        // only ever opens a `.zip` as a zip; a versioned bare stream under
        // that name is tolerated because it still holds real data.
        if p.extension().is_some_and(|x| x == "zip")
            && !bytes.starts_with(b"PK")
            && bytes.first().is_some_and(|&b| b != 0xFF)
        {
            return Err(ctx(p, "not a zip container".into()));
        }
        let stream =
            xaero_core::read_region_container(&bytes).map_err(|e| ctx(p, e.to_string()))?;
        xaero_core::decode_region(&stream).map_err(|e| ctx(p, e.to_string()))
    };
    // One side's file exactly as it stands, under its own name — or, under
    // `compat`, re-encoded as `place_region` does for a region one side has.
    let keep = |p: &Path, mtime_ms: u64| -> Result<(), String> {
        let bytes = std::fs::read(p).map_err(|e| ctx(p, e.to_string()))?;
        if opts.compat
            && xaero_core::peek_region_version(&bytes)
                .is_ok_and(|v| v.major > xaero_core::WRITE_MAJOR)
        {
            if let Some(container) = reencode_region(&bytes) {
                write_atomic(&out_path, &container, mtime_ms)?;
                transcoded.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
        }
        write_atomic(&out_dir.join(p.file_name().unwrap()), &bytes, mtime_ms)
    };
    let da = load(&pa);
    let db = load(&pb);
    match (da, db) {
        (Ok(da), Ok(db)) => {
            let (primary, secondary) = if a_primary { (&da, &db) } else { (&db, &da) };
            let merged = xaero_core::merge::merge_regions(primary, secondary);
            let stream = xaero_core::encode_region(&merged);
            // Sanity: the merge output must read back whole before we keep
            // it. If it does not, the fault is ours, and the preferred side's
            // file is worth more than a hole.
            if let Err(e) = xaero_core::check_encoded(&merged, &stream) {
                let side = if a_primary {
                    keep(&pa, ma)?;
                    "A"
                } else {
                    keep(&pb, mb)?;
                    "B"
                };
                return Ok(Some(format!(
                    "{rx}_{rz}: self-check failed, copied {side} unmerged ({e})"
                )));
            }
            let container = xaero_core::write_region_container(&stream)
                .map_err(|e| format!("zip {rx}_{rz}: {e}"))?;
            write_atomic(&out_path, &container, ma.max(mb))?;
            Ok(None)
        }
        // One side unreadable: keep the readable one rather than losing data.
        (Ok(_), Err(e)) => {
            keep(&pa, ma)?;
            Ok(Some(format!(
                "{rx}_{rz}: B side unreadable, copied A ({e})"
            )))
        }
        (Err(e), Ok(_)) => {
            keep(&pb, mb)?;
            Ok(Some(format!(
                "{rx}_{rz}: A side unreadable, copied B ({e})"
            )))
        }
        // Neither decodes — both may simply be newer than this build reads.
        // A coordinate only one side had would have been copied as it is, so
        // this one is too: the preferred side, or the other if that fails.
        (Err(ea), Err(eb)) => {
            let ((first, pf, mf), (second, ps, ms)) = if a_primary {
                (("A", &pa, ma), ("B", &pb, mb))
            } else {
                (("B", &pb, mb), ("A", &pa, ma))
            };
            let side = match keep(pf, mf) {
                Ok(()) => first,
                Err(_) => match keep(ps, ms) {
                    Ok(()) => second,
                    Err(_) => {
                        return Err(format!("{rx}_{rz}: both unreadable ({ea}; {eb})"));
                    }
                },
            };
            Ok(Some(format!(
                "{rx}_{rz}: both unreadable, copied {side} as it is ({ea}; {eb})"
            )))
        }
    }
}

/// The text of a file the merge unions, or None when there is none to read. A
/// byte that is not UTF-8 (an old Windows build wrote the system's own code
/// page) costs that one character, not the file; a file that will not read is
/// reported as missing from OUT.
fn read_text(path: &Path, report: &mut MergeReport) -> Option<String> {
    match std::fs::read(path) {
        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            report
                .copy_errors
                .push(format!("read {}: {e}", path.display()));
            None
        }
    }
}

/// Every `dimension_config.txt` of one dimension as one: the newest provides
/// the scalar lines, and the MWName lines are unioned.
fn merge_dimension_config(files: &[PathBuf], report: &mut MergeReport) -> Option<String> {
    let mut texts: Vec<(u64, String)> = files
        .iter()
        .filter_map(|p| Some((mtime_of(p), read_text(p, report)?)))
        .collect();
    texts.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
    if texts.len() < 2 {
        return texts.pop().map(|(_, text)| text);
    }
    let mw_of = |line: &str| -> Option<String> {
        let (mw, _) = line.strip_prefix("MWName:")?.split_once(':')?;
        Some(mw.to_string())
    };
    let mut lines: Vec<String> = texts[0].1.lines().map(String::from).collect();
    let mut mw_seen: BTreeSet<String> = lines.iter().filter_map(|l| mw_of(l)).collect();
    // Extra MWName lines go after the last existing one (or at the top).
    let mut insert_at = lines
        .iter()
        .rposition(|l| l.starts_with("MWName:"))
        .map_or(0, |i| i + 1);
    for line in texts[1..].iter().flat_map(|(_, text)| text.lines()) {
        if mw_of(line).is_some_and(|mw| mw_seen.insert(mw)) {
            lines.insert(insert_at, line.to_string());
            insert_at += 1;
        }
    }
    Some(lines.join("\n") + "\n")
}

fn merge_waypoint_files(
    a: Option<&Path>,
    b: Option<&Path>,
    report: &mut MergeReport,
) -> Result<Option<String>, String> {
    let ta = a.and_then(|p| read_text(p, report));
    let tb = b.and_then(|p| read_text(p, report));
    let (ta, tb) = match (ta, tb) {
        (None, None) => return Ok(None),
        (Some(t), None) => return Ok(Some(t)),
        (None, Some(t)) => return Ok(Some(t)),
        (Some(a), Some(b)) => (a, b),
    };
    let pa = parse_waypoints_file(&ta);
    let pb = parse_waypoints_file(&tb);
    let mut out = String::new();
    out.push_str("#\n#waypoint:name:initials:x:y:z:color:disabled:type:set:rotate_on_tp:tp_yaw:visibility_type:destination\n#\n");
    let mut sets: Vec<String> = Vec::new();
    for s in pa.sets.iter().chain(pb.sets.iter()) {
        if !sets.contains(s) {
            sets.push(s.clone());
        }
    }
    if !sets.is_empty() {
        out.push_str(&format!("sets:{}\n", sets.join(":")));
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for wp in pa.waypoints.iter().chain(pb.waypoints.iter()) {
        let line = format_waypoint_line(wp);
        if seen.insert(line.clone()) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    for line in pa.other_lines.iter().chain(pb.other_lines.iter()) {
        if seen.insert(line.clone()) {
            out.push_str(line);
            out.push('\n');
        }
    }
    Ok(Some(out))
}
