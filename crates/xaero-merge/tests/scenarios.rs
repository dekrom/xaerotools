//! Folder merges over small hand-built trees: the inputs a real archive only
//! holds by accident — a file a power cut filled with NULs, a region no build
//! here can decode, a source that cannot be read, a symlinked folder, the same
//! map filed under two multiworld ids — plus `compat` over a real 8.8 region.
//! Nothing here needs the corpus.

use std::path::{Path, PathBuf};

use xaero_core::model::{P_BIOME, P_BIOME_NEW, P_NOT_GRASS, P_STATE_NEW};
use xaero_core::{
    BiomeRef, DecodedRegion, FormatVersion, Palettes, Pixel, Region, Tile, TileChunk,
};
use xaero_merge::{merge_to_output, MergeOptions, MergeReport};

/// A real region written by the Minecraft 26.3 build (save version 8.8).
const MAJOR8: &[u8] = include_bytes!("../../xaero-core/tests/fixtures/major8/v8.8_null_-6_1.zip");

const WORLD: &str = "Multiplayer_test";
const OLD: i64 = 1_600_000_000;
const NEW: i64 = 1_700_000_000;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xt-merge-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A 7.8 region stream holding one stone tile at `height`.
fn region_stream(tile_slot: usize, height: i16) -> Vec<u8> {
    let mut palettes = Palettes::default();
    let mut nbt = vec![0x0A, 0x00, 0x00, 0x08, 0x00, 0x04];
    nbt.extend_from_slice(b"Name");
    nbt.extend_from_slice(&[0x00, 0x0F]);
    nbt.extend_from_slice(b"minecraft:stone");
    nbt.push(0x00);
    let st = palettes.push_state(nbt, "minecraft:stone".into());
    let bi = palettes.push_biome(b"minecraft:plains".to_vec(), "minecraft:plains".into());
    let pixel = |first: bool| {
        let h = (height as u32) & 0xFFF;
        let mut params = P_NOT_GRASS | P_BIOME | ((h & 0xFF) << 12) | ((h >> 8) << 25);
        if first {
            params |= P_STATE_NEW | P_BIOME_NEW;
        }
        Pixel {
            params,
            state: Some(st),
            height,
            legacy_height: None,
            top_height: None,
            overlays: Default::default(),
            biome: Some(BiomeRef::Palette(bi)),
        }
    };
    let mut pixels = vec![pixel(true)];
    pixels.extend((1..256).map(|_| pixel(false)));
    let mut tiles: Vec<Option<Tile>> = (0..16).map(|_| None).collect();
    tiles[tile_slot] = Some(Tile {
        pixels,
        interp_version: 1,
        cave_start: 0,
        cave_depth: 32,
    });
    xaero_core::encode_region(&DecodedRegion {
        version: FormatVersion { major: 7, minor: 8 },
        region: Region {
            chunks: vec![(0x00, TileChunk { tiles })],
        },
        palettes,
        truncated: false,
        trailing: 0,
    })
}

fn region_zip(tile_slot: usize, height: i16) -> Vec<u8> {
    xaero_core::write_region_container(&region_stream(tile_slot, height)).unwrap()
}

fn layer(root: &Path, world: &str, mw: &str) -> PathBuf {
    root.join("world-map").join(world).join("null").join(mw)
}

/// Writes `bytes` as `dir/name`, dated `secs`.
fn put(dir: &Path, name: &str, bytes: &[u8], secs: i64) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(secs, 0)).unwrap();
    path
}

fn mtime_secs(path: &Path) -> i64 {
    filetime::FileTime::from_last_modification_time(&std::fs::metadata(path).unwrap())
        .unix_seconds()
}

fn apply() -> MergeOptions {
    MergeOptions {
        apply: true,
        ..Default::default()
    }
}

fn decode(path: &Path) -> DecodedRegion {
    let bytes = std::fs::read(path).unwrap();
    xaero_core::decode_region(&xaero_core::read_region_container(&bytes).unwrap()).unwrap()
}

fn tile_count(dr: &DecodedRegion) -> usize {
    dr.region
        .chunks
        .iter()
        .map(|(_, c)| c.tiles.iter().flatten().count())
        .sum()
}

fn only_unit(report: &MergeReport) -> &xaero_merge::UnitReport {
    assert_eq!(report.units.len(), 1, "{:?}", report.units);
    &report.units[0]
}

/// 200 KB of zero bytes under a region's name — what a power cut leaves — is
/// not a region, even though a bare stream of NULs "decodes" as a
/// pre-versioned one. Newer than the good side, it used to win the conflict
/// and overwrite real tiles with its junk.
#[test]
fn a_nul_filled_zip_never_replaces_the_good_side() {
    let dir = scratch("nul");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let good = region_zip(0, 70);
    put(&layer(&a, WORLD, "mw$default"), "0_0.zip", &good, OLD);
    put(
        &layer(&b, WORLD, "mw$default"),
        "0_0.zip",
        &vec![0u8; 200_000],
        NEW,
    );

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    let unit = only_unit(&report);
    assert_eq!(unit.conflicts, 1);
    assert_eq!(unit.missing, 0);
    assert_eq!(unit.merge_errors.len(), 1, "{:?}", unit.merge_errors);
    assert!(
        unit.merge_errors[0].contains("B side unreadable, copied A"),
        "{:?}",
        unit.merge_errors
    );
    let kept = layer(&out, WORLD, "mw$default").join("0_0.zip");
    assert_eq!(std::fs::read(&kept).unwrap(), good, "A's file, untouched");
    assert_eq!(mtime_secs(&kept), OLD, "and still dated as A's");
    assert_eq!(report.total_regions_out(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The side that is kept goes to OUT as the file it is. A bare `.xaero`
/// stream stored under a `.zip` name is a file the game cannot open.
#[test]
fn a_kept_side_keeps_its_own_file_name() {
    let dir = scratch("kept-name");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let bare = region_stream(0, 70);
    put(&layer(&a, WORLD, "mw$default"), "1_1.xaero", &bare, OLD);
    put(&layer(&b, WORLD, "mw$default"), "1_1.zip", b"", NEW);

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    let out_layer = layer(&out, WORLD, "mw$default");
    assert_eq!(std::fs::read(out_layer.join("1_1.xaero")).unwrap(), bare);
    assert!(!out_layer.join("1_1.zip").exists());
    assert_eq!(only_unit(&report).missing, 0);

    // A resumed run finds the kept file under that name and leaves it alone.
    let resumed = MergeOptions {
        resume: true,
        ..apply()
    };
    merge_to_output(&a, &b, &out, &resumed).unwrap();
    assert_eq!(std::fs::read(out_layer.join("1_1.xaero")).unwrap(), bare);
    assert!(!out_layer.join("1_1.zip").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Both sides on a save version newer than this build reads: neither can be
/// merged, but a coordinate only one of them had would have been copied as it
/// is, so the hole must not open exactly where both of them explored.
#[test]
fn a_conflict_neither_side_decodes_is_copied_not_dropped() {
    let dir = scratch("both-bad");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let future = |tag: u8| {
        let mut s = vec![0xFFu8];
        s.extend_from_slice(&((9i32 << 16) | 8).to_be_bytes());
        s.push(tag);
        xaero_core::write_region_container(&s).unwrap()
    };
    let (fa, fb) = (future(1), future(2));
    put(&layer(&a, WORLD, "mw$default"), "2_2.zip", &fa, OLD);
    put(&layer(&b, WORLD, "mw$default"), "2_2.zip", &fb, NEW);

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    let unit = only_unit(&report);
    assert_eq!((unit.conflicts, unit.missing), (1, 0));
    assert!(
        unit.merge_errors[0].contains("both unreadable, copied B as it is"),
        "{:?}",
        unit.merge_errors
    );
    let kept = layer(&out, WORLD, "mw$default").join("2_2.zip");
    assert_eq!(std::fs::read(&kept).unwrap(), fb, "the newer side's file");
    assert_eq!(report.total_regions_out(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One file the disk will not give back must not end the run — or `--resume`
/// stops at it for good, and the sources are not ours to clean up. It is
/// reported, counted as missing, and everything else still arrives.
#[cfg(unix)]
#[test]
fn an_unreadable_source_file_is_reported_and_stepped_over() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("unreadable");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let la = layer(&a, WORLD, "mw$default");
    for (name, slot) in [("0_0.zip", 0), ("1_0.zip", 1), ("2_0.zip", 2)] {
        put(&la, name, &region_zip(slot, 70), OLD);
    }
    put(
        &layer(&b, WORLD, "mw$default"),
        "9_9.zip",
        &region_zip(3, 70),
        OLD,
    );
    // A second world only A has: copied whole, with one bad file of its own.
    let lone = layer(&a, "Multiplayer_lone", "mw$default");
    put(&lone, "0_0.zip", &region_zip(0, 70), OLD);
    put(&lone, "1_0.zip", &region_zip(1, 70), OLD);
    let locked = [la.join("1_0.zip"), lone.join("1_0.zip")];
    for p in &locked {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    if std::fs::File::open(&locked[0]).is_ok() {
        // Root reads whatever it likes: there is no unreadable file to test.
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let run = |opts: &MergeOptions| merge_to_output(&a, &b, &out, opts);
    let first = run(&apply());
    let resumed = run(&MergeOptions {
        resume: true,
        ..apply()
    });
    for p in &locked {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    for report in [first.unwrap(), resumed.unwrap()] {
        let unit = report.units.iter().find(|u| u.world == WORLD).unwrap();
        assert_eq!((unit.only_a, unit.only_b, unit.missing), (3, 1, 1));
        assert_eq!(unit.merge_errors.len(), 1);
        assert!(
            unit.merge_errors[0].contains("1_0.zip"),
            "{:?}",
            unit.merge_errors
        );
        assert_eq!(report.total_regions_out(), 3);
        assert_eq!(report.copy_errors.len(), 1, "{:?}", report.copy_errors);
        assert!(report.copy_errors[0].contains("Multiplayer_lone"));
    }
    let out_layer = layer(&out, WORLD, "mw$default");
    for name in ["0_0.zip", "2_0.zip", "9_9.zip"] {
        assert!(out_layer.join(name).is_file(), "{name} did not arrive");
    }
    assert!(!out_layer.join("1_0.zip").exists());
    let out_lone = layer(&out, "Multiplayer_lone", "mw$default");
    assert!(out_lone.join("0_0.zip").is_file());
    assert!(!out_lone.join("1_0.zip").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The scanner follows symlinks, so a world whose dimension folder is a link
/// to an archive is discovered and planned — and then has to be copied too.
#[cfg(unix)]
#[test]
fn a_world_copied_whole_follows_a_symlinked_folder() {
    let dir = scratch("symlink");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let archive = dir.join("archive/null");
    put(
        &archive.join("mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );
    let linked = a.join("world-map/Multiplayer_linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(&archive, linked.join("null")).unwrap();
    put(
        &layer(&b, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert!(report
        .only_worlds
        .contains(&"Multiplayer_linked (A only)".to_string()));
    assert!(report.copy_errors.is_empty());
    assert!(layer(&out, "Multiplayer_linked", "mw$default")
        .join("0_0.zip")
        .is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A copy the run was stopped on between writing and stamping is whole but
/// dated "now" — and mtime is what every later merge weighs it by.
#[test]
fn resume_restamps_a_copy_that_lost_its_mtime() {
    let dir = scratch("restamp");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    put(
        &layer(&a, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );
    put(
        &layer(&b, WORLD, "mw$default"),
        "5_5.zip",
        &region_zip(1, 70),
        OLD,
    );
    merge_to_output(&a, &b, &out, &apply()).unwrap();
    let copied = layer(&out, WORLD, "mw$default").join("0_0.zip");
    assert_eq!(mtime_secs(&copied), OLD);

    filetime::set_file_mtime(&copied, filetime::FileTime::from_unix_time(NEW, 0)).unwrap();
    let resumed = MergeOptions {
        resume: true,
        ..apply()
    };
    merge_to_output(&a, &b, &out, &resumed).unwrap();
    assert_eq!(mtime_secs(&copied), OLD);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same map filed under two multiworld ids is not merged — units are keyed
/// by that id — and the report has to say so. A second folder with nothing in
/// it is another map of the same server, which is not worth a word.
#[test]
fn one_map_under_two_multiworld_ids_is_called_out() {
    let dir = scratch("mw-ids");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    put(
        &layer(&a, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );
    put(
        &layer(&b, WORLD, "mw0,1,0"),
        "0_0.zip",
        &region_zip(1, 70),
        OLD,
    );
    let dry = merge_to_output(&a, &b, &out, &MergeOptions::default()).unwrap();
    assert_eq!(dry.units.len(), 2, "two folders, nothing paired");
    let named: Vec<&String> = dry
        .warnings
        .iter()
        .filter(|w| w.contains("mw$default/") && w.contains("mw0,1,0/"))
        .collect();
    assert_eq!(named.len(), 1, "{:?}", dry.warnings);
    assert!(named[0].contains("minecraft:overworld"), "{}", named[0]);

    // Now both sides use mw$default, and A merely has an empty second folder.
    put(
        &layer(&b, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(1, 70),
        OLD,
    );
    std::fs::remove_dir_all(layer(&b, WORLD, "mw0,1,0")).unwrap();
    std::fs::create_dir_all(layer(&a, WORLD, "mw0,1,0")).unwrap();
    let dry = merge_to_output(&a, &b, &out, &MergeOptions::default()).unwrap();
    assert!(dry.warnings.is_empty(), "{:?}", dry.warnings);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A region only one side has is copied byte for byte — which, for a file the
/// 26.3 build saved, means OUT holds something an older game moves aside.
/// `compat` re-encodes exactly those, in paired worlds and in worlds copied
/// whole, and leaves every other file as the copy it always was.
#[test]
fn compat_reencodes_regions_older_games_cannot_read() {
    let dir = scratch("compat");
    let (a, b) = (dir.join("a"), dir.join("b"));
    let plain = region_zip(0, 70);
    let la = layer(&a, WORLD, "mw$default");
    put(&la, "-6_1.zip", MAJOR8, OLD);
    put(&la, "0_0.zip", &plain, OLD);
    put(&layer(&b, WORLD, "mw$default"), "7_7.zip", &plain, OLD);
    put(
        &layer(&a, "Multiplayer_lone", "mw$default"),
        "-6_1.zip",
        MAJOR8,
        OLD,
    );
    let original =
        xaero_core::decode_region(&xaero_core::read_region_container(MAJOR8).unwrap()).unwrap();
    assert_eq!((original.version.major, original.version.minor), (8, 8));

    // Without the flag: verbatim, as before.
    let out = dir.join("out-verbatim");
    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert_eq!(report.transcoded, 0);
    assert_eq!(
        std::fs::read(layer(&out, WORLD, "mw$default").join("-6_1.zip")).unwrap(),
        MAJOR8
    );

    let compat = MergeOptions {
        compat: true,
        ..Default::default()
    };
    let out = dir.join("out-compat");
    let dry = merge_to_output(&a, &b, &out, &compat).unwrap();
    assert_eq!(dry.transcoded, 2, "the dry run counts what apply will do");
    assert!(!out.exists(), "and writes nothing");

    let report = merge_to_output(
        &a,
        &b,
        &out,
        &MergeOptions {
            apply: true,
            ..compat
        },
    )
    .unwrap();
    assert_eq!(report.transcoded, 2);
    for world in [WORLD, "Multiplayer_lone"] {
        let path = layer(&out, world, "mw$default").join("-6_1.zip");
        let dr = decode(&path);
        assert_eq!((dr.version.major, dr.version.minor), (7, 8), "{world}");
        assert!(!dr.truncated && dr.trailing == 0);
        assert_eq!(tile_count(&dr), tile_count(&original));
        assert_eq!(dr.palettes.state_names, original.palettes.state_names);
        assert_eq!(mtime_secs(&path), OLD, "{world}: dated as its source");
    }
    assert_eq!(
        std::fs::read(layer(&out, WORLD, "mw$default").join("0_0.zip")).unwrap(),
        plain,
        "a 7.8 region is still a plain copy"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// One database that is not a database must not end the merge: the regions
/// and every other database still arrive, and OUT keeps the side that opens.
#[test]
fn a_database_that_will_not_open_does_not_stop_the_merge() {
    let dir = scratch("bad-db");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    put(
        &layer(&a, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );
    put(
        &layer(&b, WORLD, "mw$default"),
        "5_5.zip",
        &region_zip(1, 70),
        OLD,
    );
    let (wa, wb) = (
        a.join("world-map").join(WORLD),
        b.join("world-map").join(WORLD),
    );
    // Any SQLite file will do for "opens as a database"; the vault writes one.
    let good = wb.join("XaeroPlusPortals.db");
    drop(xaero_db::vault::Vault::open(&good).unwrap());
    filetime::set_file_mtime(&good, filetime::FileTime::from_unix_time(OLD, 0)).unwrap();
    let good_bytes = std::fs::read(&good).unwrap();
    // The newer side, and so the base of the merge, is garbage.
    put(&wa, "XaeroPlusPortals.db", &[0x5Au8; 4096], NEW);

    let dry = merge_to_output(&a, &b, &out, &MergeOptions::default()).unwrap();
    assert_eq!(dry.db_errors.len(), 1, "{:?}", dry.db_errors);
    assert!(!out.exists());

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert_eq!(report.db_errors.len(), 1, "{:?}", report.db_errors);
    let line = &report.db_errors[0];
    assert!(line.starts_with("db XaeroPlusPortals.db: "), "{line}");
    assert!(line.ends_with("kept B's copy, unmerged"), "{line}");
    let kept = out
        .join("world-map")
        .join(WORLD)
        .join("XaeroPlusPortals.db");
    assert_eq!(std::fs::read(&kept).unwrap(), good_bytes);
    assert_eq!(report.total_regions_out(), 2);
    let out_layer = layer(&out, WORLD, "mw$default");
    assert!(out_layer.join("0_0.zip").is_file() && out_layer.join("5_5.zip").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A link back up a world's own tree is entered once. Followed blindly it was
/// walked to the kernel's symlink limit, writing the folder ~40 times into OUT.
#[cfg(unix)]
#[test]
fn a_link_back_up_the_tree_is_copied_once() {
    let dir = scratch("symlink-cycle");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let la = layer(&a, "Multiplayer_loop", "mw$default");
    put(&la, "5_6.zip", &region_zip(0, 70), OLD);
    std::os::unix::fs::symlink("..", la.join("backup-link")).unwrap();
    put(
        &layer(&b, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert!(report.copy_errors.is_empty(), "{:?}", report.copy_errors);
    let copies = walk_count(&out.join("world-map/Multiplayer_loop"), "5_6.zip");
    assert_eq!(copies, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn walk_count(dir: &Path, name: &str) -> usize {
    let mut n = 0;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let ft = entry.file_type().unwrap();
        if ft.is_dir() {
            n += walk_count(&entry.path(), name);
        } else if entry.file_name() == name {
            n += 1;
        }
    }
    n
}

/// Under `compat`, the side kept from a conflict whose other side will not
/// read is re-encoded like any region only one side has.
#[test]
fn compat_reencodes_the_side_kept_from_a_conflict() {
    let dir = scratch("compat-kept");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    put(&layer(&a, WORLD, "mw$default"), "-6_1.zip", MAJOR8, OLD);
    put(
        &layer(&b, WORLD, "mw$default"),
        "-6_1.zip",
        &vec![0u8; 200_000],
        NEW,
    );
    let report = merge_to_output(
        &a,
        &b,
        &out,
        &MergeOptions {
            apply: true,
            compat: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report.transcoded, 1);
    let path = layer(&out, WORLD, "mw$default").join("-6_1.zip");
    let dr = decode(&path);
    assert_eq!((dr.version.major, dr.version.minor), (7, 8));
    assert_eq!(mtime_secs(&path), OLD, "dated as the side it came from");
    assert_eq!(only_unit(&report).merge_errors.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A database SQLite will not snapshot, in a world copied whole, is copied as
/// its main file and reported — no longer the end of the run, and of every
/// resume after it.
#[test]
fn a_database_that_will_not_snapshot_is_copied_as_it_is() {
    let dir = scratch("db-snapshot");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    put(
        &layer(&a, "Multiplayer_lone", "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );
    let wa = a.join("world-map/Multiplayer_lone");
    // Rows waiting in a WAL send the copy through SQLite, which refuses a
    // main file that is not a database.
    let db = put(&wa, "XaeroPlusNewChunks.db", &[0x5Au8; 4096], OLD);
    put(&wa, "XaeroPlusNewChunks.db-wal", &[1u8; 100], OLD);
    put(
        &layer(&b, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );

    for resume in [false, true] {
        let report = merge_to_output(
            &a,
            &b,
            &out,
            &MergeOptions {
                apply: true,
                resume,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.db_errors.len(), 1, "{:?}", report.db_errors);
        assert!(report.copy_errors.is_empty(), "{:?}", report.copy_errors);
        let copied = out.join("world-map/Multiplayer_lone/XaeroPlusNewChunks.db");
        assert_eq!(std::fs::read(&copied).unwrap(), std::fs::read(&db).unwrap());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A second name for a folder — `DIM0 -> null`, so both of XaeroPlus's
/// overworld folder settings find the map — is copied under both names; only
/// a link back up the tree is cut.
#[cfg(unix)]
#[test]
fn a_second_name_for_a_folder_is_copied_under_both() {
    let dir = scratch("symlink-alias");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let la = layer(&a, "Multiplayer_alias", "mw$default");
    put(&la, "5_6.zip", &region_zip(0, 70), OLD);
    let world = a.join("world-map/Multiplayer_alias");
    std::os::unix::fs::symlink("null", world.join("DIM0")).unwrap();
    put(
        &layer(&b, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );

    // And with the link made first, which most filesystems list first.
    let a2 = dir.join("a2");
    let world2 = a2.join("world-map/Multiplayer_alias");
    std::fs::create_dir_all(&world2).unwrap();
    std::os::unix::fs::symlink("null", world2.join("DIM0")).unwrap();
    put(
        &layer(&a2, "Multiplayer_alias", "mw$default"),
        "5_6.zip",
        &region_zip(0, 70),
        OLD,
    );

    for (src, out) in [(&a, out), (&a2, dir.join("out2"))] {
        let report = merge_to_output(src, &b, &out, &apply()).unwrap();
        assert!(report.copy_errors.is_empty(), "{:?}", report.copy_errors);
        let ow = out.join("world-map/Multiplayer_alias");
        for dim in ["null", "DIM0"] {
            assert!(ow.join(dim).join("mw$default/5_6.zip").is_file(), "{dim}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A link to the folder above a world — the client's whole world-map tree —
/// would hold the world again, and every other one.
#[cfg(unix)]
#[test]
fn a_link_above_the_world_is_not_followed() {
    let dir = scratch("symlink-above");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let la = layer(&a, "Multiplayer_up", "mw$default");
    put(&la, "5_6.zip", &region_zip(0, 70), OLD);
    std::os::unix::fs::symlink("../../..", la.join("wm")).unwrap();
    put(
        &layer(&b, WORLD, "mw$default"),
        "0_0.zip",
        &region_zip(0, 70),
        OLD,
    );

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert!(report.copy_errors.is_empty(), "{:?}", report.copy_errors);
    assert_eq!(
        walk_count(&out.join("world-map/Multiplayer_up"), "5_6.zip"),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Multiplayer_x.org` and `Multiplayer_X.org` are two folders on Linux and
/// one on Windows and macOS, where the second copy replaced the first.
#[test]
fn worlds_that_differ_only_in_case_are_not_written_over_each_other() {
    let dir = scratch("case");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let zip = region_zip(0, 70);
    put(
        &layer(&a, "Multiplayer_x.org", "mw$default"),
        "0_0.zip",
        &zip,
        NEW,
    );
    put(
        &layer(&b, "Multiplayer_X.org", "mw$default"),
        "0_0.zip",
        &zip,
        OLD,
    );
    let run = merge_to_output(&a, &b, &out, &apply());
    if cfg!(any(windows, target_os = "macos")) {
        let err = run.unwrap_err();
        assert!(err.contains("--alias"), "{err}");
        assert!(!out.exists(), "refused before anything was written");
    } else {
        let report = run.unwrap();
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(
            report.warnings[0].contains("--alias"),
            "{:?}",
            report.warnings
        );
    }
    // The alias it asks for settles it.
    let aliased = MergeOptions {
        aliases: vec![("Multiplayer_x.org".into(), "Multiplayer_X.org".into())],
        ..apply()
    };
    let report = merge_to_output(&a, &b, &dir.join("out2"), &aliased).unwrap();
    assert_eq!(report.warnings, Vec::<String>::new());
    assert_eq!(only_unit(&report).conflicts, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A folder that cannot be listed holds regions nobody counted: the merge has
/// to say so, whether the world is copied whole or merged as a pair.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_read_is_never_left_out_quietly() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("locked-dir");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let zip = region_zip(0, 70);
    for root in [&a, &b] {
        put(&layer(root, WORLD, "mw$default"), "0_0.zip", &zip, OLD);
    }
    let lone = layer(&a, "Multiplayer_lone", "mw$default");
    put(&lone, "0_0.zip", &zip, OLD);
    let nether = a.join("world-map").join(WORLD).join("DIM-1");
    put(&nether.join("mw$default"), "0_0.zip", &zip, OLD);
    let lock = |p: &Path, mode| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    lock(&lone, 0o000);
    if std::fs::read_dir(&lone).is_ok() {
        // Root reads whatever it likes: there is nothing to test.
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let whole = merge_to_output(&a, &b, &out, &apply());
    lock(&lone, 0o755);
    lock(&nether, 0o000);
    let paired = merge_to_output(&a, &b, &dir.join("out2"), &apply());
    lock(&nether, 0o755);

    let errors = whole.unwrap().copy_errors;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("Multiplayer_lone"), "{errors:?}");
    let err = paired.unwrap_err();
    assert!(err.contains("DIM-1"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A folder the scan does not take for a dimension is not merged, but its
/// regions are not dropped without a word either. The mod's own caches and
/// backups are, on purpose.
#[test]
fn a_folder_that_is_no_known_dimension_is_named() {
    let dir = scratch("unknown-dim");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let zip = region_zip(0, 70);
    for root in [&a, &b] {
        put(&layer(root, WORLD, "mw$default"), "0_0.zip", &zip, OLD);
    }
    let world = a.join("world-map").join(WORLD);
    put(&world.join("DIM7/mw$default"), "0_0.zip", &zip, OLD);
    put(&world.join("XaeroPlus-db-backups"), "x.db", b"", OLD);
    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0].contains("DIM7/"),
        "{:?}",
        report.warnings
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run without `compat` leaves plain copies of 8.8 regions in OUT, the last
/// one perhaps cut short. Resumed with `compat`, being there proves nothing.
#[test]
fn compat_does_not_trust_what_a_run_without_it_left() {
    let dir = scratch("resume-compat");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let la = layer(&a, WORLD, "mw$default");
    put(&la, "-6_1.zip", MAJOR8, OLD);
    put(&la, "5_5.zip", MAJOR8, OLD);
    put(
        &layer(&b, WORLD, "mw$default"),
        "7_7.zip",
        &region_zip(0, 70),
        OLD,
    );
    merge_to_output(&a, &b, &out, &apply()).unwrap();
    let out_layer = layer(&out, WORLD, "mw$default");
    std::fs::write(out_layer.join("5_5.zip"), &MAJOR8[..1000]).unwrap();

    let resume = MergeOptions {
        compat: true,
        resume: true,
        ..apply()
    };
    let report = merge_to_output(&a, &b, &out, &resume).unwrap();
    assert_eq!(report.transcoded, 2);
    for name in ["-6_1.zip", "5_5.zip"] {
        assert_eq!(decode(&out_layer.join(name)).version.major, 7, "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Waypoints survive a byte that is not UTF-8, and the layout from before
/// there were dimension folders: files right in the world folder.
#[test]
fn waypoint_files_of_old_builds_are_merged_too() {
    let dir = scratch("old-waypoints");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    for root in [&a, &b] {
        put(
            &layer(root, WORLD, "mw$default"),
            "0_0.zip",
            &region_zip(0, 70),
            OLD,
        );
    }
    let line = |name: &[u8]| {
        let mut l = b"waypoint:".to_vec();
        l.extend_from_slice(name);
        l.extend_from_slice(b":W:1:64:2:0:false:0:gui.xaero_default:false:0:false\n");
        l
    };
    let minimap = |root: &Path, world: &str| root.join("minimap").join(world);
    let file = "mw$default_1.txt";
    put(
        &minimap(&a, WORLD).join("dim%0"),
        file,
        &line(b"caf\xe9"),
        NEW,
    );
    put(&minimap(&b, WORLD).join("dim%0"), file, &line(b"base"), OLD);
    put(&minimap(&a, WORLD), "waypoints.txt", &line(b"loose-a"), OLD);
    put(&minimap(&b, WORLD), "waypoints.txt", &line(b"loose-b"), OLD);
    put(
        &minimap(&a, "Multiplayer_old"),
        "waypoints.txt",
        &line(b"alone"),
        OLD,
    );

    let report = merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert_eq!(report.waypoint_files_merged, 2);
    let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
    let dim = read(minimap(&out, WORLD).join("dim%0").join(file));
    assert!(
        dim.contains("waypoint:caf") && dim.contains("waypoint:base"),
        "{dim}"
    );
    let loose = read(minimap(&out, WORLD).join("waypoints.txt"));
    assert!(
        loose.contains("loose-a") && loose.contains("loose-b"),
        "{loose}"
    );
    let alone = read(minimap(&out, "Multiplayer_old").join("waypoints.txt"));
    assert!(alone.contains("alone"), "{alone}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Archives get marked read-only. Windows will not date such a copy, and no
/// system lets a resumed run write into one.
#[test]
fn read_only_sources_are_merged_and_resumed() {
    let dir = scratch("read-only");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let zip = region_zip(0, 70);
    let ro = put(&layer(&a, WORLD, "mw$default"), "0_0.zip", &zip, OLD);
    put(&layer(&b, WORLD, "mw$default"), "1_0.zip", &zip, OLD);
    let set_read_only = |on: bool| {
        let mut perms = std::fs::metadata(&ro).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(on);
        std::fs::set_permissions(&ro, perms).unwrap();
    };
    set_read_only(true);
    let first = merge_to_output(&a, &b, &out, &apply());
    let copy = layer(&out, WORLD, "mw$default").join("0_0.zip");
    let writable = std::fs::metadata(&copy).is_ok_and(|m| !m.permissions().readonly());
    // Cut short, as an interrupted run leaves it.
    let cut = std::fs::write(&copy, &zip[..10]);
    let resume = MergeOptions {
        resume: true,
        ..apply()
    };
    let resumed = merge_to_output(&a, &b, &out, &resume);
    set_read_only(false);

    first.unwrap();
    assert!(writable, "the copy took over the read-only bit");
    cut.unwrap();
    resumed.unwrap();
    assert_eq!(std::fs::read(&copy).unwrap(), zip);
    assert_eq!(mtime_secs(&copy), OLD);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `null/` and `DIM0/` are one dimension, and the game opens one of the two:
/// every layer of it has to land in the same folder of OUT.
#[test]
fn a_dimension_under_two_names_ends_up_in_one_folder() {
    let dir = scratch("null-dim0");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    let zip = region_zip(0, 70);
    let world = |root: &Path| root.join("world-map").join(WORLD);
    let (null, dim0) = (world(&a).join("null"), world(&b).join("DIM0"));
    put(&null.join("mw$default"), "0_0.zip", &zip, OLD);
    put(&null.join("mw$default/caves/3"), "0_0.zip", &zip, OLD);
    put(&null, "dimension_config.txt", b"MWName:mw$a:From A\n", OLD);
    put(&dim0.join("mw$default"), "1_0.zip", &zip, OLD);
    put(&dim0, "dimension_config.txt", b"MWName:mw$b:From B\n", NEW);

    merge_to_output(&a, &b, &out, &apply()).unwrap();
    assert!(!world(&out).join("null").exists());
    let merged = world(&out).join("DIM0");
    for region in ["0_0.zip", "1_0.zip", "caves/3/0_0.zip"] {
        assert!(merged.join("mw$default").join(region).is_file(), "{region}");
    }
    let config = std::fs::read_to_string(merged.join("dimension_config.txt")).unwrap();
    assert_eq!(config, "MWName:mw$b:From B\nMWName:mw$a:From A\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A misspelt world id used to merge nothing and report success.
#[test]
fn a_world_id_that_matches_nothing_is_not_ignored() {
    let dir = scratch("typo");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    for root in [&a, &b] {
        put(
            &layer(root, WORLD, "mw$default"),
            "0_0.zip",
            &region_zip(0, 70),
            OLD,
        );
    }
    let server = |ids: &[&str]| MergeOptions {
        servers: ids.iter().map(|s| s.to_string()).collect(),
        ..apply()
    };
    let err = merge_to_output(&a, &b, &out, &server(&[WORLD, "Multiplayer_tset"])).unwrap_err();
    assert!(
        err.contains("Multiplayer_tset") && err.contains(WORLD),
        "{err}"
    );
    assert!(!out.exists());
    let alias = MergeOptions {
        aliases: vec![("foo".into(), "bar".into())],
        ..server(&[WORLD])
    };
    let report = merge_to_output(&a, &b, &out, &alias).unwrap();
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0].contains("foo=bar"),
        "{:?}",
        report.warnings
    );
    let _ = std::fs::remove_dir_all(&dir);
}
