//! End-to-end checks of the archivist subcommands against the sample corpus.
//!
//! `render` is asserted pixel-for-pixel against `render-region` so the stitch
//! path can never silently drift from the single-region renderer, and `doctor`
//! is pointed at a scratch tree of deliberately broken files. The corpus lives
//! outside the repo; the corpus tests are `#[ignore]`d, so they report as
//! skipped and never as passed. Point XAERO_CORPUS at a copy to run them.
//!
//! Nothing here ever writes inside the corpus.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The 1.21.8 half of the corpus: one world with a 4-region End dimension.
fn corpus_root_1218() -> PathBuf {
    test_support::corpus_root()
        .expect("XAERO_CORPUS")
        .join("xaero1.21.8")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("xaerotools-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn xt(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_xaerotools"))
        .args(args)
        .output()
        .expect("run xaerotools")
}

fn read_png(path: &Path) -> (u32, u32, Vec<u8>) {
    let file = std::io::BufReader::new(std::fs::File::open(path).expect("open png"));
    let dec = png::Decoder::new(file);
    let mut reader = dec.read_info().expect("png info");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("png size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

#[test]
#[ignore = "requires corpus (XAERO_CORPUS)"]
fn render_stitch_matches_render_region() {
    let root = corpus_root_1218();
    let dir = scratch("render");
    let stitched = dir.join("end.png");
    let single = dir.join("region.png");
    let out = xt(&[
        "render",
        "--root",
        root.to_str().unwrap(),
        "--world",
        "Multiplayer_2b2t",
        "--dim",
        "DIM1",
        "--all",
        "-o",
        stitched.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "render failed: {out:?}");

    // The End map is exactly regions (-1,-1)..(0,0), so --all is 2x2 natively.
    let (w, h, stitch) = read_png(&stitched);
    assert_eq!((w, h), (1024, 1024));

    let region = root
        .join("world-map/Multiplayer_2b2t/DIM1/mw$default")
        .join("-1_-1.zip");
    let out = xt(&[
        "render-region",
        region.to_str().unwrap(),
        "-o",
        single.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "render-region failed: {out:?}");
    let (rw, rh, one) = read_png(&single);
    assert_eq!((rw, rh), (512, 512));

    // (-1,-1) is the top-left quadrant of the stitch.
    for y in 0..512usize {
        let a = &stitch[y * 1024 * 4..y * 1024 * 4 + 512 * 4];
        let b = &one[y * 512 * 4..(y + 1) * 512 * 4];
        assert_eq!(a, b, "row {y} differs from the single-region render");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "requires corpus (XAERO_CORPUS)"]
fn render_refuses_an_oversized_box() {
    let root = corpus_root_1218();
    let dir = scratch("cap");
    let out = xt(&[
        "render",
        "--root",
        root.to_str().unwrap(),
        "--world",
        "Multiplayer_2b2t",
        "--dim",
        "DIM1",
        "--all",
        "--max-px",
        "100",
        "-o",
        dir.join("big.png").to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(2));
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(msg.contains("over the 100 px cap"), "{msg}");
    assert!(!dir.join("big.png").exists(), "capped render wrote a file");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One unreadable file in a 431 GB archive must cost its own square and
/// nothing else.
#[test]
fn render_leaves_a_hole_for_a_region_it_cannot_decode() {
    let dir = scratch("hole");
    let map = dir.join("world-map/Multiplayer_test/null/mw$default");
    std::fs::create_dir_all(&map).expect("scratch world");
    let mut good = vec![0xFFu8];
    good.extend_from_slice(&((7i32 << 16) | 8).to_be_bytes());
    good.push(0x00); // chunk marker (0,0)
    good.extend(std::iter::repeat_n(0xFFu8, 16 * 4)); // 16 tiles, all "absent"
    std::fs::write(map.join("0_0.xaero"), &good).unwrap();
    std::fs::write(map.join("1_0.zip"), b"PK\x03\x04not really a zip").unwrap();

    let png = dir.join("row.png");
    let out = xt(&[
        "render",
        "--root",
        dir.to_str().unwrap(),
        "--all",
        "-o",
        png.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "render aborted: {out:?}");
    let msg = String::from_utf8_lossy(&out.stderr);
    assert!(msg.contains("1 region(s) could not be decoded"), "{msg}");
    let (w, h, px) = read_png(&png);
    assert_eq!((w, h), (1024, 512));
    // The right half — region 1_0 — is the hole, and it is fully transparent.
    for y in 0..h as usize {
        let row = &px[y * 1024 * 4..(y + 1) * 1024 * 4];
        assert!(
            row[512 * 4..].iter().all(|&b| b == 0),
            "row {y} of the hole is not transparent"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "requires corpus (XAERO_CORPUS)"]
fn stats_json_describes_the_corpus() {
    let root = corpus_root_1218();
    let out = xt(&[
        "stats",
        "--root",
        root.to_str().unwrap(),
        "--world",
        "Multiplayer_2b2t",
        "--json",
    ]);
    assert!(out.status.success(), "stats failed: {out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stats json");
    let world = &v["worlds"][0];
    assert_eq!(world["world"], "Multiplayer_2b2t");
    let end = world["layers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["dim"] == "DIM1" && l["layer"] == "surface")
        .expect("DIM1 surface layer");
    assert_eq!(end["regions"], 4);
    assert_eq!(end["bounds"], serde_json::json!([-1, -1, 0, 0]));
    assert_eq!(end["versions"]["7.8"], 4);
    assert!(end["chunksExplored"].as_u64().unwrap() > 0);
    assert!(v["totals"]["bytes"].as_u64().unwrap() > 0);
    // The highlight DBs are counted read-only.
    assert!(
        world["databases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["db"] == "XaeroPlusNewChunks.db")
    );
    // Waypoints come from the minimap tree, which has 8 in the Nether file.
    assert_eq!(world["waypoints"]["waypoints"], 8);
    assert_eq!(world["waypoints"]["files"], 2);
    assert_eq!(v["totals"]["waypoints"]["waypoints"], 8);
    // The whole-archive version histogram sums the per-layer ones.
    assert_eq!(v["mode"], "sample");
    let read = v["totals"]["versionHeadersRead"].as_u64().unwrap();
    let hist: u64 = v["totals"]["versions"]
        .as_object()
        .unwrap()
        .values()
        .map(|n| n.as_u64().unwrap())
        .sum();
    assert_eq!(read, hist);
    assert!(hist >= 4, "{hist}");
}

#[test]
#[ignore = "requires corpus (XAERO_CORPUS)"]
fn doctor_is_quiet_on_a_healthy_corpus() {
    let root = corpus_root_1218();
    let out = xt(&[
        "doctor",
        "--root",
        root.to_str().unwrap(),
        "--full",
        "--json",
    ]);
    assert!(out.status.success(), "doctor failed to run: {out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    assert_eq!(v["findings"], 0, "doctor flagged the corpus: {v}");
    assert_eq!(v["regionsChecked"], v["regionsTotal"]);
}

#[test]
fn doctor_names_every_way_a_region_can_be_bad() {
    let dir = scratch("doctor");
    let map = dir.join("world-map/Multiplayer_test/null/mw$default");
    std::fs::create_dir_all(&map).expect("scratch world");
    // 0_0: a valid, tiny 7.8 region (header + one absent-tile chunk).
    let mut good = vec![0xFFu8];
    good.extend_from_slice(&((7i32 << 16) | 8).to_be_bytes());
    good.push(0x00); // chunk marker (0,0)
    good.extend(std::iter::repeat_n(0xFFu8, 16 * 4)); // 16 tiles, all "absent"
    std::fs::write(map.join("0_0.xaero"), &good).unwrap();
    // 1_0: same stream cut mid-chunk -> decodes, truncated = true.
    std::fs::write(map.join("1_0.xaero"), &good[..good.len() - 10]).unwrap();
    // 2_0: a save version newer than the codec accepts.
    let mut future = vec![0xFFu8];
    future.extend_from_slice(&((9i32 << 16) | 8).to_be_bytes());
    std::fs::write(map.join("2_0.xaero"), future).unwrap();
    // 3_0: nothing at all — reported from the index, never decoded.
    std::fs::write(map.join("3_0.xaero"), b"").unwrap();
    // 4_0: non-empty rubbish that is neither a zip nor a region stream.
    std::fs::write(map.join("4_0.zip"), b"PK\x03\x04not really a zip").unwrap();

    let out = xt(&[
        "doctor",
        "--root",
        dir.to_str().unwrap(),
        "--full",
        "--json",
    ]);
    // Findings are not errors — a survey that ran is a success.
    assert_eq!(out.status.code(), Some(0), "doctor should exit 0: {out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    // The zero-byte file is counted from the index, so only four are decoded.
    let layer = &v["worlds"][0]["layers"][0];
    assert_eq!(v["regionsChecked"], 4);
    assert_eq!(v["findings"], 4);
    let issues = layer["issues"].as_array().unwrap();
    let kinds: Vec<&str> = issues.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert!(kinds.contains(&"empty file"), "{kinds:?}");
    assert!(kinds.contains(&"truncated"), "{kinds:?}");
    assert!(kinds.contains(&"unsupported"), "{kinds:?}");
    assert!(kinds.contains(&"unreadable"), "{kinds:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A region Xaero moved into a `<version>_backup_<n>` dir and never wrote back
/// is the only copy of that map square, and the live index cannot see it.
#[test]
fn doctor_finds_regions_that_survive_only_as_copies() {
    let dir = scratch("alternates");
    let map = dir.join("world-map/Multiplayer_test/null/mw$default");
    std::fs::create_dir_all(map.join("393224_backup_0")).expect("scratch world");
    let mut region = vec![0xFFu8];
    region.extend_from_slice(&((7i32 << 16) | 8).to_be_bytes());
    region.push(0x00); // chunk marker (0,0)
    region.extend(std::iter::repeat_n(0xFFu8, 16 * 4)); // 16 tiles, all "absent"
    // 0_0 is live; 7_7 exists only inside the backup dir.
    std::fs::write(map.join("0_0.xaero"), &region).unwrap();
    std::fs::write(map.join("393224_backup_0/0_0.xaero"), &region).unwrap();
    std::fs::write(map.join("393224_backup_0/7_7.xaero"), &region).unwrap();
    // A Syncthing conflict copy beside the live file.
    std::fs::write(
        map.join("0_0.sync-conflict-20240705-215039-QQNGROR.xaero"),
        &region,
    )
    .unwrap();

    let out = xt(&[
        "doctor",
        "--root",
        dir.to_str().unwrap(),
        "--full",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0), "doctor should exit 0: {out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    // Only the live 0_0 is a region; the copies are found by name, not decoded.
    assert_eq!(v["regionsChecked"], 1);
    let issues = v["worlds"][0]["layers"][0]["issues"].as_array().unwrap();
    let backup = issues
        .iter()
        .find(|i| i["kind"] == "backup only")
        .expect("backup-only finding");
    assert_eq!(backup["count"], 1, "0_0 has a live copy, 7_7 does not");
    assert!(
        backup["examples"][0]
            .as_str()
            .unwrap()
            .ends_with("7_7.xaero"),
        "{backup}"
    );
    let conflict = issues
        .iter()
        .find(|i| i["kind"] == "sync conflict")
        .expect("sync-conflict finding");
    assert_eq!(conflict["count"], 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A flag left without its value, a malformed --alias or --prefer, and
/// `--port 0` are usage errors (exit 2 with a message), never an index panic
/// with a backtrace (exit 101). `help` is not an error.
#[test]
fn usage_errors_do_not_panic() {
    for args in [
        &["serve", "--root"][..],
        &["merge", "a", "b", "-o"],
        &["merge", "a", "b", "-o", "out", "--alias", "no-equals"],
        &["merge", "a", "b", "-o", "out", "--prefer", "B"],
        &["serve", "--port", "0"],
        &["serve", "--lan"],
        &["serve", "--lan", "--password-file"],
        &["render", "--bbox"],
        &["stats", "--sample"],
        &["doctor", "--world"],
        &["tokens", "list", "--config"],
        &["waypoints", "list", "--vault"],
    ] {
        let out = xt(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("panicked"),
            "{args:?} panicked"
        );
    }
    assert_eq!(xt(&["help"]).status.code(), Some(0));
    assert_eq!(xt(&["--help"]).status.code(), Some(0));
    assert_eq!(xt(&["bogus"]).status.code(), Some(2));
}

/// `--password-file` takes the first line of the file; a missing or empty file,
/// or mixing it with `--password`, is a usage error (exit 2) so a misconfigured
/// server never comes up unprotected.
#[test]
fn password_file_misuse_is_a_usage_error() {
    let dir = scratch("pwfile");
    let empty = dir.join("empty");
    std::fs::write(&empty, "\n").expect("write empty password file");
    let empty = empty.to_str().unwrap();
    let missing = dir.join("missing");
    let missing = missing.to_str().unwrap();
    for args in [
        &["serve", "--lan", "--password-file", missing][..],
        &["serve", "--lan", "--password-file", empty],
        &[
            "serve",
            "--lan",
            "--password",
            "pw",
            "--password-file",
            missing,
        ],
        &[
            "serve",
            "--lan",
            "--password-file",
            missing,
            "--password",
            "pw",
        ],
    ] {
        let out = xt(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("--password-file"), "{args:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?} panicked");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs a `serve` that must refuse to start. A regression would serve
/// forever, so it is killed after a while and then has no exit code.
fn xt_refused(args: &[&str]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_xaerotools"))
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run xaerotools");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while child.try_wait().expect("wait for xaerotools").is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.wait_with_output().expect("xaerotools output")
}

/// `serve` flags that keep a refused start away from the user's own data.
fn scratch_serve_args(dir: &Path) -> Vec<String> {
    let empty = dir.join("empty");
    std::fs::create_dir_all(&empty).expect("empty root");
    [
        ("--root", empty),
        ("--config", dir.join("config.json")),
        ("--vault", dir.join("vault.db")),
        ("--ingest-dir", dir.join("ingest")),
    ]
    .into_iter()
    .flat_map(|(flag, path)| [flag.to_string(), path.display().to_string()])
    .collect()
}

/// Behind a proxy that forwards `Host: 127.0.0.1`, a server without a
/// password treats every visitor as the local user, so the proxy flag alone
/// must not start one.
#[test]
fn ingest_require_token_without_a_password_is_refused() {
    let dir = scratch("require-token");
    // A held port: were the flag accepted, the start would stop there too,
    // with a message this test does not take for the refusal.
    let held = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("hold a port");
    let port = held.local_addr().expect("held port").port().to_string();
    let mut args = vec![
        "serve".to_string(),
        "--ingest-require-token".to_string(),
        "--port".to_string(),
        port,
    ];
    args.extend(scratch_serve_args(&dir));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = xt_refused(&args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--password-file"), "{stderr}");
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Only the default local start walks to the next free port; a port the user
/// named is one friends and clients already hold.
#[test]
fn a_busy_port_given_with_port_is_an_error() {
    let dir = scratch("busy-port");
    let held = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("hold a port");
    let port = held.local_addr().expect("held port").port().to_string();
    let mut args = vec!["serve".to_string(), "--port".to_string(), port.clone()];
    args.extend(scratch_serve_args(&dir));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = xt_refused(&args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(&format!("port {port} is already in use")),
        "{stderr}"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tokens_generate_mints_every_name_it_can_use() {
    let dir = scratch("tokens");
    let config = dir.join("config.json");
    let config = config.to_str().unwrap();
    let tokens = |out: &std::process::Output| -> usize {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()))
            .count()
    };
    let list =
        || String::from_utf8_lossy(&xt(&["tokens", "list", "--config", config]).stdout).to_string();

    let out = xt(&[
        "tokens", "generate", "Alice", "Bob", " Carol ", "--config", config,
    ]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(tokens(&out), 3);
    let listed = list();
    assert!(listed.lines().any(|l| l.starts_with("Carol  ")), "{listed}");

    // A name region ingest would refuse stops the run before anything is written.
    for bad in ["bad/name", "", ".Floodgate", "José"] {
        let out = xt(&["tokens", "generate", "Dave", bad, "--config", config]);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {out:?}");
        assert!(!list().contains("Dave"), "{bad:?}");
    }

    let out = xt(&["tokens", "generate", "Alice", "--config", config]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("replaced Alice's existing token — the old one stopped working"),
        "{out:?}"
    );

    let out = xt(&["tokens", "revoke", "Alice", "Bob", "--config", config]);
    assert!(out.status.success(), "{out:?}");
    let listed = list();
    assert!(
        !listed.contains("Alice") && !listed.contains("Bob"),
        "{listed}"
    );
    let out = xt(&["tokens", "revoke", "Carol", "Nobody", "--config", config]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!list().contains("Carol"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A valid, tiny 7.8 region stream: header plus one chunk of absent tiles.
fn empty_region() -> Vec<u8> {
    let mut s = vec![0xFFu8];
    s.extend_from_slice(&((7i32 << 16) | 8).to_be_bytes());
    s.push(0x00);
    s.extend(std::iter::repeat_n(0xFFu8, 16 * 4));
    s
}

/// A finished merge has to say what the output is for: the last step — getting
/// it into the game — is the one nobody can guess. A dry run has nothing to
/// install, and a unit row names its world, since several pairs share a table.
#[test]
fn merge_ends_by_saying_how_to_use_the_output() {
    let dir = scratch("merge-hint");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    for (root, name) in [(&a, "0_0.xaero"), (&b, "1_0.xaero")] {
        let map = root.join("world-map/Multiplayer_test/null/mw$default");
        std::fs::create_dir_all(&map).expect("scratch world");
        std::fs::write(map.join(name), empty_region()).unwrap();
    }
    let args = [
        "merge",
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ];
    let dry = xt(&args);
    let text = String::from_utf8_lossy(&dry.stdout).into_owned();
    assert_eq!(dry.status.code(), Some(0), "{dry:?}");
    assert!(text.contains("Multiplayer_test/null/mw$default"), "{text}");
    assert!(text.contains("DRY RUN"), "{text}");
    assert!(!text.contains("To play on the merged map"), "{text}");

    let applied = xt(&[&args[..], &["--apply"]].concat());
    let text = String::from_utf8_lossy(&applied.stdout).into_owned();
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    assert!(text.contains("total region files out: 2"), "{text}");
    let hint = format!(
        "To play on the merged map: close the game, then replace each world folder in\n\
         .minecraft/xaero/world-map/ and .minecraft/xaero/minimap/ with its copy from\n\
         {} (keep the old folders as a backup).\n",
        out.display()
    );
    assert!(text.ends_with(&hint), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A conflict where one side could not be read still ends with that
/// coordinate in OUT — the other side's file. That is not a clean merge, and
/// the exit status says so, but it is not a hole either and must not be
/// reported as one.
#[test]
fn merge_tells_a_kept_side_from_a_missing_region() {
    let dir = scratch("merge-kept");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    for (root, name, bytes) in [
        (&a, "0_0.xaero", empty_region()),
        (&b, "0_0.zip", Vec::new()),
    ] {
        let map = root.join("world-map/Multiplayer_test/null/mw$default");
        std::fs::create_dir_all(&map).expect("scratch world");
        std::fs::write(map.join(name), bytes).unwrap();
    }
    let run = xt(&[
        "merge",
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--apply",
    ]);
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    assert!(
        stdout.contains("! 0_0: B side unreadable, copied A"),
        "{stdout}"
    );
    assert!(stdout.contains("total region files out: 1"), "{stdout}");
    assert!(
        stderr.contains("1 region(s) could not be merged, one side's file was kept as it is"),
        "{stderr}"
    );
    assert!(!stderr.contains("OUT is incomplete"), "{stderr}");
    assert!(!stdout.contains("To play on the merged map"), "{stdout}");
    assert!(
        out.join("world-map/Multiplayer_test/null/mw$default/0_0.xaero")
            .is_file()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--compat` reaches the merger and the report says what it did.
#[test]
fn merge_compat_reports_the_regions_it_reencoded() {
    const MAJOR8: &[u8] =
        include_bytes!("../../xaero-core/tests/fixtures/major8/v8.8_null_-6_1.zip");
    let dir = scratch("merge-compat");
    let (a, b, out) = (dir.join("a"), dir.join("b"), dir.join("out"));
    for (root, name, bytes) in [
        (&a, "-6_1.zip", MAJOR8.to_vec()),
        (&b, "1_0.xaero", empty_region()),
    ] {
        let map = root.join("world-map/Multiplayer_test/null/mw$default");
        std::fs::create_dir_all(&map).expect("scratch world");
        std::fs::write(map.join(name), bytes).unwrap();
    }
    let args = [
        "merge",
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "--compat",
    ];
    let dry = xt(&args);
    let text = String::from_utf8_lossy(&dry.stdout).into_owned();
    assert_eq!(dry.status.code(), Some(0), "{dry:?}");
    assert!(
        text.contains("8.x regions to re-encode as 7.8 (--compat): 1"),
        "{text}"
    );

    let applied = xt(&[&args[..], &["--apply"]].concat());
    let text = String::from_utf8_lossy(&applied.stdout).into_owned();
    assert_eq!(applied.status.code(), Some(0), "{applied:?}");
    assert!(
        text.contains("8.x regions re-encoded as 7.8 (--compat): 1"),
        "{text}"
    );
    let written = out.join("world-map/Multiplayer_test/null/mw$default/-6_1.zip");
    let probe = xt(&[
        "render-region",
        written.to_str().unwrap(),
        "-o",
        dir.join("probe.png").to_str().unwrap(),
    ]);
    assert!(probe.status.success(), "{probe:?}");
    let described = String::from_utf8_lossy(&probe.stderr).into_owned();
    assert!(described.contains(": v7.8 "), "{described}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `db-merge -o` names the output whatever the user likes, and a file a friend
/// sent rarely keeps its name: the rule still has to follow what the base is.
/// LavaColumns stores a column height where every other module stores a time.
#[test]
#[ignore = "requires corpus (XAERO_CORPUS)"]
fn db_merge_into_a_copy_keeps_the_lava_rule() {
    let corpus = test_support::corpus_root().expect("XAERO_CORPUS");
    let dir = scratch("dbmerge-lava");
    let db = "world-map/Multiplayer_2b2t/XaeroPlusLavaColumns.db";
    let base = dir.join("XaeroPlusLavaColumns.db");
    let src = dir.join("lava-from-bob.db");
    std::fs::copy(corpus.join("xaero1.21.8").join(db), &base).unwrap();
    std::fs::copy(corpus.join("xaero1.21.4").join(db), &src).unwrap();
    let merged = dir.join("Merged.db");
    let run = xt(&[
        "db-merge",
        base.to_str().unwrap(),
        src.to_str().unwrap(),
        "-o",
        merged.to_str().unwrap(),
        "--apply",
    ]);
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    assert!(text.contains("overlaps keep the tallest column"), "{text}");
    assert!(merged.is_file());

    // The same inputs as a dry run, read back as JSON.
    let other = dir.join("Other.db");
    let run = xt(&[
        "db-merge",
        base.to_str().unwrap(),
        src.to_str().unwrap(),
        "-o",
        other.to_str().unwrap(),
        "--json",
    ]);
    let v: serde_json::Value = serde_json::from_slice(&run.stdout).expect("db-merge json");
    assert_eq!(v["overlap_rule"], "tallest");
    assert!(!other.exists(), "a dry run writes nothing");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One uncompressed Anvil chunk holding `block` from Y 64 to 79, or — with no
/// block — a chunk in the layout Minecraft used before 1.18.
fn anvil_chunk(block: Option<&str>) -> Vec<u8> {
    fn key(out: &mut Vec<u8>, tag: u8, name: &str) {
        out.push(tag);
        text(out, name);
    }
    fn text(out: &mut Vec<u8>, s: &str) {
        out.extend((s.len() as u16).to_be_bytes());
        out.extend(s.as_bytes());
    }
    let mut b = vec![10, 0, 0];
    let Some(block) = block else {
        key(&mut b, 10, "Level");
        b.extend([0, 0]);
        return b;
    };
    key(&mut b, 8, "Status");
    text(&mut b, "minecraft:full");
    key(&mut b, 9, "sections");
    b.push(10);
    b.extend(1i32.to_be_bytes());
    key(&mut b, 1, "Y");
    b.push(4);
    key(&mut b, 10, "block_states");
    key(&mut b, 9, "palette");
    b.push(10);
    b.extend(1i32.to_be_bytes());
    key(&mut b, 8, "Name");
    text(&mut b, block);
    b.extend([0, 0, 0, 0]);
    b
}

/// An `.mca` file with `chunks` in its first slots, stored with compression
/// `scheme` (3: none) and dated 2023.
fn mca(chunks: &[Vec<u8>], scheme: u8) -> Vec<u8> {
    let mut file = vec![0u8; 8192];
    for (i, chunk) in chunks.iter().enumerate() {
        let sector = file.len() / 4096;
        let mut data = ((chunk.len() + 1) as u32).to_be_bytes().to_vec();
        data.push(scheme);
        data.extend(chunk);
        data.resize(data.len().next_multiple_of(4096), 0);
        let location = ((sector << 8) | (data.len() / 4096)) as u32;
        file[i * 4..i * 4 + 4].copy_from_slice(&location.to_be_bytes());
        file[4096 + i * 4..4100 + i * 4].copy_from_slice(&1_700_000_000u32.to_be_bytes());
        file.extend(data);
    }
    file
}

fn write_mca(dir: &Path, name: &str, bytes: &[u8]) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), bytes).unwrap();
}

/// Runs `import-anvil --src SRC --dim DIM` and lists what it wrote, as
/// `<dimension folder>/<region>`.
fn import_anvil(src: &Path, dim: &str, out: &Path) -> (std::process::Output, Vec<String>) {
    let run = xt(&[
        "import-anvil",
        "--src",
        src.to_str().unwrap(),
        "--dim",
        dim,
        // The one slab of stone these chunks hold would pass for the roof.
        "--no-nether-roof-removal",
        "--world",
        "W",
        "-o",
        out.to_str().unwrap(),
    ]);
    let mut wrote = Vec::new();
    for folder in ["null", "DIM-1", "DIM1"] {
        let map = out.join("W").join(folder).join("mw$default");
        for e in std::fs::read_dir(map).into_iter().flatten().flatten() {
            wrote.push(format!("{folder}/{}", e.file_name().to_string_lossy()));
        }
    }
    wrote.sort();
    (run, wrote)
}

/// A world folder holds three dimensions, and the entities and points of
/// interest of each, all in files named `r.X.Z.mca`. Only the terrain of the
/// dimension asked for may come out, from either folder layout.
#[test]
fn import_anvil_takes_one_dimension_out_of_a_world_folder() {
    let dir = scratch("anvil-dims");
    let old = dir.join("old");
    let new = dir.join("new/dimensions/minecraft");
    let stone = mca(&[anvil_chunk(Some("minecraft:stone"))], 3);
    let junk = mca(&[vec![10, 0, 0, 0]], 3);
    for (region, old_dir, new_dir) in [
        ("r.0.0.mca", old.clone(), new.join("overworld")),
        ("r.1.1.mca", old.join("DIM-1"), new.join("the_nether")),
        ("r.-2.-2.mca", old.join("DIM1"), new.join("the_end")),
    ] {
        for d in [old_dir, new_dir] {
            write_mca(&d.join("region"), region, &stone);
            write_mca(&d.join("entities"), region, &junk);
            write_mca(&d.join("poi"), region, &junk);
        }
    }
    write_mca(&new.join("../mod/moon/region"), "r.9.9.mca", &stone);
    for world in [&old, &dir.join("new")] {
        std::fs::write(world.join("level.dat"), b"").unwrap();
    }
    for (n, world) in [&old, &dir.join("new")].into_iter().enumerate() {
        for (dim, want) in [
            ("overworld", "null/0_0.zip"),
            ("nether", "DIM-1/1_1.zip"),
            ("end", "DIM1/-2_-2.zip"),
        ] {
            let (run, wrote) = import_anvil(world, dim, &dir.join(format!("out-{n}-{dim}")));
            assert_eq!(run.status.code(), Some(0), "{dim}: {run:?}");
            assert_eq!(wrote, [want], "{dim}: {run:?}");
        }
    }
    // Named directly, a folder is taken at its word.
    let (_, wrote) = import_anvil(&old.join("DIM-1"), "nether", &dir.join("out-direct"));
    assert_eq!(wrote, ["DIM-1/1_1.zip"]);

    // Two worlds under one --src: neither copy is the obvious one.
    let (run, wrote) = import_anvil(&dir, "overworld", &dir.join("out-both"));
    assert_eq!(run.status.code(), Some(2), "{run:?}");
    assert!(wrote.is_empty(), "{wrote:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the importer cannot read must not pass for empty ground: a chunk is
/// left unmapped, and a region with nothing readable in it is a failure.
#[test]
fn import_anvil_reports_what_it_cannot_read() {
    let dir = scratch("anvil-unreadable");
    let stone = anvil_chunk(Some("minecraft:stone"));
    let old = anvil_chunk(None);
    write_mca(
        &dir.join("mixed"),
        "r.0.0.mca",
        &mca(&[stone.clone(), old.clone()], 3),
    );
    write_mca(&dir.join("old"), "r.0.0.mca", &mca(&[old], 3));
    write_mca(&dir.join("lz4"), "r.0.0.mca", &mca(&[stone], 4));

    let out = dir.join("out-mixed");
    let (run, wrote) = import_anvil(&dir.join("mixed"), "overworld", &out);
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    assert!(text.contains("1 mapped, 1 unreadable"), "{text}");
    assert!(text.contains("before Minecraft 1.18"), "{text}");
    assert_eq!(wrote, ["null/0_0.zip"]);
    let bytes = std::fs::read(out.join("W/null/mw$default/0_0.zip")).unwrap();
    let region = xaero_core::decode_region(&xaero_core::read_region_container(&bytes).unwrap());
    let tiles: usize = (region.unwrap().region.chunks.iter())
        .map(|(_, c)| c.tiles.iter().flatten().count())
        .sum();
    assert_eq!(tiles, 1, "the old chunk came out as a tile of air");

    for (src, why) in [("old", "before Minecraft 1.18"), ("lz4", "compression 4")] {
        let (run, wrote) = import_anvil(&dir.join(src), "overworld", &dir.join("out").join(src));
        let text = String::from_utf8_lossy(&run.stderr).into_owned();
        assert_eq!(run.status.code(), Some(1), "{run:?}");
        assert!(text.contains(why), "{text}");
        assert!(wrote.is_empty(), "{wrote:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without --root the sync takes the folders added in the browser as well:
/// what it does not see, it files as deleted in game.
#[test]
fn waypoints_sync_reads_the_folders_added_in_the_browser() {
    let dir = scratch("sync-roots");
    let root = dir.join("added");
    let dim = root.join("xaero/minimap/Multiplayer_test/dim%0");
    std::fs::create_dir_all(&dim).unwrap();
    std::fs::write(
        dim.join("mw$default_1.txt"),
        "waypoint:base:B:1:64:2:0:false:0:gui.xaero_default:false:0:false\n",
    )
    .unwrap();
    let data = dir.join("data/xaerotools");
    std::fs::create_dir_all(&data).unwrap();
    let config = serde_json::json!({ "roots": [root], "tokens": [] });
    std::fs::write(data.join("config.json"), config.to_string()).unwrap();
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_xaerotools"))
        .args(["waypoints", "sync"])
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("HOME", &home)
        .output()
        .expect("run xaerotools");
    assert_eq!(run.status.code(), Some(0), "{run:?}");
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    assert!(
        text.contains("synced 1 live waypoints from 1 worlds"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
