//! xaerotools CLI. `print_help` below is the list of subcommands; the three
//! read-only archivist ones live in their own modules:
//!   render — stitch a block-coordinate box of one layer into a PNG
//!   stats  — make an archive describe itself
//!   doctor — report what cannot be read, or is only left as a copy
//! `render-region` stays here as the dev aid it always was: one region, one PNG.

mod archive;
mod doctor;
mod import_anvil;
mod import_zvcr;
mod render;
mod stats;

use std::path::{Path, PathBuf};

use xaero_core::render::{ColorTable, RenderOpts};

pub(crate) static COLORTABLE: &[u8] = include_bytes!("../../../assets/colortable.bin");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("render-region") => render_region_cmd(&args[1..]),
        Some("render") => render::render_cmd(&args[1..]),
        Some("stats") => stats::stats_cmd(&args[1..]),
        Some("doctor") => doctor::doctor_cmd(&args[1..]),
        Some("serve") => serve_cmd(&args[1..], false),
        Some("merge") => merge_cmd(&args[1..]),
        Some("import-anvil") => import_anvil::import_anvil_cmd(&args[1..]),
        Some("import-zvcr") => import_zvcr::import_zvcr_cmd(&args[1..]),
        Some("db-merge") => db_merge_cmd(&args[1..]),
        Some("waypoints") => waypoints_cmd(&args[1..]),
        Some("tokens") => tokens_cmd(&args[1..]),
        // A bug report that cannot name its build is unanswerable.
        Some("--version" | "-V") => println!("xaerotools {}", env!("CARGO_PKG_VERSION")),
        // Bare invocation is the double-click path: open the browser for the
        // user, they were never going to read a listening-on line.
        None => serve_cmd(&[], true),
        Some("help" | "--help" | "-h") => print_help(),
        _ => {
            print_help();
            std::process::exit(2);
        }
    }
}

fn print_help() {
    eprintln!("XaeroTools — view, merge and protect your Xaero's World Map data");
    eprintln!();
    eprintln!("USAGE:");
    eprintln!(
        "  xaerotools                    open your maps in the browser (auto-detects .minecraft)"
    );
    eprintln!("  xaerotools serve [--root PATH]... [--port N] [--open]");
    eprintln!("                   [--lan] [--password PW | --password-file PATH]");
    eprintln!("                   [--vault PATH] [--atlas-dir PATH]");
    eprintln!("                   [--config PATH] [--ingest-dir PATH] [--ingest-no-caves]");
    eprintln!("                   [--ingest-require-token] [--ingest-alias FROM=TO]...");
    eprintln!("                   [--live-poll]");
    eprintln!("  xaerotools render --bbox x1,z1,x2,z2 | --all  -o out.png");
    eprintln!("                   [--root PATH]... [--world W] [--dim D] [--mw MW]");
    eprintln!("                   [--cave N | --layer surface|cave:N] [--roof]");
    eprintln!("                   [--zoom 0..-9 | --scale PX] [--max-px N]");
    eprintln!("  xaerotools stats  [--root PATH]... [--world W] [--sample N | --full]");
    eprintln!("                   [--no-dbs] [--json]");
    eprintln!("  xaerotools doctor [--root PATH]... [--world W] [--sample N | --full] [--json]");
    eprintln!("  xaerotools merge <A> <B> -o OUT [--apply] [--prefer mtime|a|b] [--resume]");
    eprintln!("                   [--compat] [--server NAME]... [--alias X=Y]... [--yes] [--json]");
    eprintln!("  xaerotools db-merge <BASE.db> <SRC.db>... [-o OUT.db] [--apply] [--json]");
    eprintln!("  xaerotools import-anvil --src DIR... -o OUT_ROOT [--dim D] [--world W] [--mw MW]");
    eprintln!("  xaerotools import-zvcr --src DIR... -o OUT_ROOT [--world W] [--mw MW]");
    eprintln!("                   [--threads N] [--limit N] [--overwrite] [--dry-run]");
    eprintln!("                   [--no-nether-roof-removal]");
    eprintln!("  xaerotools waypoints sync   [--root PATH]... [--vault PATH]");
    eprintln!("  xaerotools waypoints list   [--world W] [--archived-only] [--vault PATH]");
    eprintln!("  xaerotools waypoints export --world W -o DIR [--include-archived] [--vault PATH]");
    eprintln!("  xaerotools tokens generate <player>... [--config PATH]");
    eprintln!("  xaerotools tokens list|revoke <player>... [--config PATH]");
    eprintln!("  xaerotools render-region <region.zip> -o out.png [--cave] [--debug-missing]");
    eprintln!("  xaerotools --version");
    eprintln!();
    eprintln!("The waypoint vault backs up every waypoint it ever sees (all accounts,");
    eprintln!("all instances) — deleting one in game never removes it from the vault.");
    eprintln!("Sync runs automatically whenever the viewer starts.");
    eprintln!();
    eprintln!("Tokens authenticate the addon's POST /ingest/v1/* requests — live markers, map");
    eprintln!("upload (per-player backup + merged group map), live chunk preview, XaeroPlus");
    eprintln!("highlights; a running server picks up generate/revoke within a second.");
    eprintln!("Each client names the world folder after how it reaches the server;");
    eprintln!("--ingest-alias stores uploads for world folder FROM under TO, so friends'");
    eprintln!("spellings (e.g. Multiplayer_2b2t.org=Multiplayer_2b2t) build one map.");
    eprintln!();
    eprintln!("render exports a block-coordinate box as one PNG (--bbox is snapped");
    eprintln!("outward to whole 512-block regions); stats and doctor are read-only");
    eprintln!("surveys that sample regions unless --full is given. doctor reports");
    eprintln!("what it cannot read, and regions left only in a backup or conflict");
    eprintln!("copy; findings are not errors, so it exits 0 unless it could not run.");
}

// ------------------------------------------------------------ ingest tokens --

fn tokens_cmd(args: &[String]) {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let mut config_path: Option<PathBuf> = None;
    let mut names: Vec<String> = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--config" => {
                config_path = Some(PathBuf::from(value(rest, &mut i, "--config")));
            }
            other if !other.starts_with('-') => names.push(other.to_string()),
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    use xaerotools_server::config;
    let path = config_path.unwrap_or_else(config::default_config_path);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    // Mutations lock + re-load so they never clobber a concurrent write by a
    // running server (roots added via the web UI).
    match sub {
        "generate" => {
            if names.is_empty() {
                eprintln!("usage: xaerotools tokens generate <player>... [--config PATH]");
                std::process::exit(2);
            }
            // The rule region ingest and the Share panel apply, checked for
            // every name before anything is written: a token whose name the
            // server refuses would show a marker but never upload a region.
            let mut players: Vec<&str> = Vec::new();
            for name in &names {
                let player = name.trim();
                if !xaerotools_server::safe_segment(player) {
                    die(
                        2,
                        &format!(
                            "{name:?}: player name must be a plain name (letters, digits, space, _-. and similar; max 128)"
                        ),
                    );
                }
                if !players.contains(&player) {
                    players.push(player);
                }
            }
            let minted = config::with_file_lock(&path, || {
                let mut cfg = config::load(&path)?;
                let minted: Vec<(&str, String, bool)> = players
                    .iter()
                    .map(|player| {
                        let replaced = cfg.tokens.iter().any(|t| t.player == *player);
                        (*player, cfg.set_token(player, now), replaced)
                    })
                    .collect();
                config::save(&path, &cfg)?;
                Ok::<_, String>(minted)
            })
            .unwrap_or_else(|e| {
                eprintln!("config: {e}");
                std::process::exit(1);
            });
            for (player, token, replaced) in &minted {
                if *replaced {
                    println!("replaced {player}'s existing token — the old one stopped working");
                }
                println!(
                    "token for {player} (shown once — store it in the client config, never in shell args):"
                );
                println!("{token}");
                println!();
            }
            println!(
                "use it as:  Authorization: Bearer <token>  on POST /ingest/v1/{{position,region,preview,highlights}}"
            );
        }
        "list" => {
            let cfg = config::load(&path).unwrap_or_else(|e| {
                eprintln!("config: {e}");
                std::process::exit(1);
            });
            if cfg.tokens.is_empty() {
                println!("no tokens — create one with: xaerotools tokens generate <player>");
            }
            for t in &cfg.tokens {
                let age_days = now.saturating_sub(t.created_ms) / 86_400_000;
                println!(
                    "{}  {}…  created {}",
                    t.player,
                    &t.token[..8.min(t.token.len())],
                    if age_days == 0 {
                        "today".to_string()
                    } else {
                        format!("{age_days}d ago")
                    }
                );
            }
        }
        "revoke" => {
            if names.is_empty() {
                eprintln!("usage: xaerotools tokens revoke <player>... [--config PATH]");
                std::process::exit(2);
            }
            let mut players: Vec<&str> = Vec::new();
            for name in &names {
                if !players.contains(&name.as_str()) {
                    players.push(name);
                }
            }
            let revoked = config::with_file_lock(&path, || {
                let mut cfg = config::load(&path)?;
                let revoked: Vec<bool> = players.iter().map(|p| cfg.revoke_token(p)).collect();
                if revoked.contains(&true) {
                    config::save(&path, &cfg)?;
                }
                Ok::<Vec<bool>, String>(revoked)
            })
            .unwrap_or_else(|e| {
                eprintln!("config: {e}");
                std::process::exit(1);
            });
            for (player, revoked) in players.iter().zip(&revoked) {
                if *revoked {
                    println!("revoked {player}'s token (a running server notices within ~1s)");
                } else {
                    eprintln!("no token for {player}");
                }
            }
            if revoked.contains(&false) {
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!("usage: xaerotools tokens <generate|list|revoke> (see xaerotools help)");
            std::process::exit(2);
        }
    }
}

// --------------------------------------------------------- waypoints vault --

fn waypoints_cmd(args: &[String]) {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut vault_path: Option<PathBuf> = None;
    let mut world: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut archived_only = false;
    let mut include_archived = false;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--root" => {
                roots.push(PathBuf::from(value(rest, &mut i, "--root")));
            }
            "--vault" => {
                vault_path = Some(PathBuf::from(value(rest, &mut i, "--vault")));
            }
            "--world" => {
                world = Some(value(rest, &mut i, "--world"));
            }
            "-o" => {
                out = Some(PathBuf::from(value(rest, &mut i, "-o")));
            }
            "--archived-only" => archived_only = true,
            "--include-archived" => include_archived = true,
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let vault_path = vault_path.unwrap_or_else(xaero_db::vault::default_vault_path);
    let mut vault = xaero_db::vault::Vault::open(&vault_path).unwrap_or_else(|e| {
        eprintln!("vault: {e}");
        std::process::exit(1);
    });

    match sub {
        "sync" => {
            if roots.is_empty() {
                roots = xaero_scan::default_root_candidates();
                // Folders added in the browser too: a waypoint the sync does
                // not see is filed as deleted in game.
                use xaerotools_server::config;
                let cfg = config::load(&config::default_config_path()).unwrap_or_else(|e| {
                    eprintln!("config: {e}");
                    std::process::exit(1);
                });
                for r in cfg.roots {
                    if !roots.contains(&r) {
                        roots.push(r);
                    }
                }
            }
            if roots.is_empty() {
                eprintln!("no Xaero data found — pass --root <path>");
                std::process::exit(1);
            }
            let worlds = xaerotools_server::discover_worlds(&roots);
            let batches = xaerotools_server::collect_vault_batches(&worlds);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            match vault.sync(&batches, now) {
                Ok(r) => println!(
                    "synced {} live waypoints from {} worlds: {} new, {} revived, {} newly archived\nvault {} now holds {} waypoints ({} archived)",
                    r.seen,
                    worlds.len(),
                    r.added,
                    r.revived,
                    r.newly_archived,
                    vault_path.display(),
                    r.total,
                    r.archived_total
                ),
                Err(e) => {
                    eprintln!("sync failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        "list" => match world {
            None => {
                for (world, total, archived) in vault.worlds().unwrap_or_default() {
                    println!("{world}: {total} waypoints ({archived} archived)");
                }
            }
            Some(w) => {
                for wp in vault
                    .waypoints_for_world(&w, archived_only)
                    .unwrap_or_default()
                {
                    println!(
                        "{}{} [{}] {}, {}, {}",
                        wp.name,
                        if wp.present { "" } else { " (archived)" },
                        wp.dim_key,
                        wp.x,
                        wp.y.map(|v| v.to_string()).unwrap_or_else(|| "~".into()),
                        wp.z
                    );
                }
            }
        },
        "export" => {
            let (Some(world), Some(out)) = (world, out) else {
                eprintln!("export needs --world <id> and -o <dir>");
                std::process::exit(2);
            };
            // Collect the (dim, mw_file) groups present for this world.
            let all = vault.waypoints_for_world(&world, false).unwrap_or_default();
            let mut groups: Vec<(String, String)> = all
                .iter()
                .map(|w| (w.dim_key.clone(), w.mw_file.clone()))
                .collect();
            groups.sort();
            groups.dedup();
            if groups.is_empty() {
                eprintln!(
                    "vault has no waypoints for world {world} — run `xaerotools waypoints sync` first"
                );
                std::process::exit(1);
            }
            for (dim_key, mw_file) in groups {
                let dim = match dim_key.as_str() {
                    "minecraft:overworld" => xaero_core::naming::Dimension::Overworld,
                    "minecraft:the_nether" => xaero_core::naming::Dimension::Nether,
                    "minecraft:the_end" => xaero_core::naming::Dimension::End,
                    other => xaero_core::naming::Dimension::Custom(other.to_string()),
                };
                let text = vault
                    .export_file(&world, &dim_key, &mw_file, include_archived)
                    .unwrap_or_else(|e| {
                        eprintln!("export failed: {e}");
                        std::process::exit(1);
                    });
                let dir = out
                    .join("minimap")
                    .join(&world)
                    .join(dim.to_minimap_folder());
                std::fs::create_dir_all(&dir).expect("mkdir export dir");
                let file = dir.join(&mw_file);
                std::fs::write(&file, text).expect("write export");
                println!("wrote {}", file.display());
            }
            println!("\nTo restore in game: copy the exported `minimap/{world}/...` folders into");
            println!(".minecraft/xaero/minimap/ (game closed), replacing or renaming as needed.");
        }
        _ => {
            eprintln!("usage: xaerotools waypoints <sync|list|export> (see xaerotools help)");
            std::process::exit(2);
        }
    }
}

fn merge_cmd(args: &[String]) {
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut out: Option<PathBuf> = None;
    let mut opts = xaero_merge::MergeOptions::default();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                out = Some(PathBuf::from(value(args, &mut i, "-o")));
            }
            "--apply" => opts.apply = true,
            "--resume" => opts.resume = true,
            "--compat" => opts.compat = true,
            "--yes" => opts.auto_alias = true,
            "--json" => json = true,
            "--server" => {
                opts.servers.push(value(args, &mut i, "--server"));
            }
            "--alias" => {
                let alias = value(args, &mut i, "--alias");
                let Some((x, y)) = alias.split_once('=') else {
                    die(2, "--alias must be A-id=B-id");
                };
                opts.aliases.push((x.to_string(), y.to_string()));
            }
            "--prefer" => {
                opts.prefer = match value(args, &mut i, "--prefer").as_str() {
                    "a" => xaero_merge::Prefer::A,
                    "b" => xaero_merge::Prefer::B,
                    "mtime" => xaero_merge::Prefer::Mtime,
                    other => die(2, &format!("--prefer must be mtime, a or b (got {other})")),
                };
            }
            other if !other.starts_with('-') => positional.push(PathBuf::from(other)),
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if positional.len() != 2 {
        eprintln!("merge needs exactly two source roots (A B) and -o OUT");
        std::process::exit(2);
    }
    let out = out.unwrap_or_else(|| {
        eprintln!("merge needs -o OUT (a fresh output directory)");
        std::process::exit(2);
    });
    // The counter goes to stderr and is wiped before the report; a dry run
    // only stats the trees and has nothing to wait for — unless --compat
    // makes it read every region one side has for its save version.
    opts.progress = (opts.apply || opts.compat) && !json;
    // The output guard (empty unless --resume, never inside a source) lives in
    // merge_to_output, so the web UI's merge tool is held to the same rule.
    let report = match xaero_merge::merge_to_output(&positional[0], &positional[1], &out, &opts) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("merge failed: {e}");
            std::process::exit(1);
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        print_merge_report(&report, &out, opts.compat);
    }
    // Anything that did not reach OUT, or reached it from one side only, is
    // not a successful run, however much else was written.
    let missing = report.units.iter().map(|u| u.missing).sum::<usize>() + report.copy_errors.len();
    let kept: usize = report
        .units
        .iter()
        .map(|u| u.merge_errors.len() - u.missing)
        .sum();
    let dbs = report.db_errors.len();
    if missing > 0 {
        eprintln!("{missing} file(s) did not reach OUT — see the ! lines above; OUT is incomplete");
    }
    if kept > 0 {
        eprintln!(
            "{kept} region(s) could not be merged, one side's file was kept as it is — see the ! lines above"
        );
    }
    if dbs > 0 {
        eprintln!("{dbs} database(s) could not be merged — see the ! lines above");
    }
    if missing + kept + dbs > 0 {
        std::process::exit(1);
    }
    if report.applied && !json {
        println!("\nTo play on the merged map: close the game, then replace each world folder in");
        println!(".minecraft/xaero/world-map/ and .minecraft/xaero/minimap/ with its copy from");
        println!("{} (keep the old folders as a backup).", out.display());
    }
}

fn print_merge_report(r: &xaero_merge::MergeReport, out: &std::path::Path, compat: bool) {
    if !r.suggested_aliases.is_empty() {
        println!("Suggested world pairings (re-run with --yes or --alias to accept):");
        for (a, b) in &r.suggested_aliases {
            println!("  --alias \"{a}={b}\"");
        }
        println!();
    }
    for (a, b) in &r.world_pairs {
        println!("merging world: {a}  +  {b}");
    }
    for w in &r.only_worlds {
        println!("copying whole world: {w}");
    }
    for w in &r.warnings {
        println!("warning: {w}");
    }
    println!();
    // Several world pairs share one table, so a row names its world too.
    let rows: Vec<(String, &xaero_merge::UnitReport)> = r
        .units
        .iter()
        .map(|u| {
            let layer = match u.cave {
                None => String::new(),
                Some(n) => format!(" cave:{n}"),
            };
            (format!("{}/{}/{}{layer}", u.world, u.dim, u.mw), u)
        })
        .collect();
    let width = rows
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0)
        .max(28);
    println!(
        "{:<width$} {:>8} {:>8} {:>9}",
        "unit", "A only", "B only", "conflicts"
    );
    for (label, u) in &rows {
        println!(
            "{label:<width$} {:>8} {:>8} {:>9}",
            u.only_a, u.only_b, u.conflicts
        );
        for e in &u.merge_errors {
            println!("    ! {e}");
        }
    }
    println!("total region files out: {}", r.total_regions_out());
    if compat {
        println!(
            "8.x regions {} as 7.8 (--compat): {}",
            if r.applied {
                "re-encoded"
            } else {
                "to re-encode"
            },
            r.transcoded
        );
    }
    for e in &r.copy_errors {
        println!("    ! {e}");
    }
    for db in &r.dbs {
        for t in &db.tables {
            println!(
                "db {} [{}]: {} + {} rows, {} overlap -> {}",
                std::path::Path::new(&db.dest)
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
                t.table,
                t.dest_rows_before,
                t.source_rows,
                t.overlap,
                t.dest_rows_after
            );
        }
    }
    for e in &r.db_errors {
        println!("    ! {e}");
    }
    println!("waypoint files merged: {}", r.waypoint_files_merged);
    if r.applied {
        println!("\nDONE — merged data written to {}", out.display());
        println!(
            "Open it with: xaerotools serve --root \"{}\"",
            out.display()
        );
    } else {
        println!(
            "\nDRY RUN — nothing written. Re-run with --apply to merge into {}",
            out.display()
        );
    }
}

fn db_merge_cmd(args: &[String]) {
    let mut positional: Vec<PathBuf> = Vec::new();
    let mut out: Option<PathBuf> = None;
    let mut apply = false;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                out = Some(PathBuf::from(value(args, &mut i, "-o")));
            }
            "--apply" => apply = true,
            "--json" => json = true,
            other if !other.starts_with('-') => positional.push(PathBuf::from(other)),
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if positional.len() < 2 {
        eprintln!("db-merge needs a BASE.db and at least one SRC.db");
        std::process::exit(2);
    }
    let base = positional[0].clone();
    if apply && out.is_none() {
        eprintln!(
            "note: merging IN PLACE into {} (use -o OUT.db to keep it untouched)",
            base.display()
        );
    }
    let sources: Vec<&std::path::Path> = positional[1..].iter().map(|p| p.as_path()).collect();
    match xaero_db::merge::merge_databases(&base, &sources, out.as_deref(), apply) {
        Ok(report) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                for t in &report.tables {
                    println!(
                        "[{}] {} + {} rows, {} overlap -> {}",
                        t.table, t.dest_rows_before, t.source_rows, t.overlap, t.dest_rows_after
                    );
                }
                println!(
                    "overlaps keep {}",
                    match report.overlap_rule {
                        "tallest" => "the tallest column (LavaColumns: foundTime is a height)",
                        "base" => "the row BASE already has",
                        _ => "the oldest foundTime",
                    }
                );
                if apply {
                    println!("DONE -> {}", report.dest);
                } else {
                    println!("DRY RUN — nothing written. Re-run with --apply.");
                }
            }
        }
        Err(e) => {
            eprintln!("db-merge failed: {e}");
            std::process::exit(1);
        }
    }
}

fn serve_cmd(args: &[String], open_default: bool) {
    let mut config = xaerotools_server::ServerConfig::default();
    let mut open = open_default;
    let mut lan = false;
    let mut port: u16 = 45746;
    let mut port_given = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                config
                    .roots
                    .push(PathBuf::from(value(args, &mut i, "--root")));
            }
            "--port" => {
                port_given = true;
                port = match value(args, &mut i, "--port").parse() {
                    Ok(0) => die(
                        2,
                        "--port 0 would pick a random port nobody can be told about",
                    ),
                    Ok(p) => p,
                    Err(_) => die(2, "--port must be a number"),
                };
            }
            "--lan" => lan = true,
            "--password" => {
                if config.password.is_some() {
                    die(2, "--password / --password-file: give one of them, once");
                }
                config.password = Some(value(args, &mut i, "--password"));
            }
            "--password-file" => {
                if config.password.is_some() {
                    die(2, "--password / --password-file: give one of them, once");
                }
                let path = PathBuf::from(value(args, &mut i, "--password-file"));
                config.password = Some(read_password_file(&path));
            }
            "--vault" => {
                config.vault_path = Some(PathBuf::from(value(args, &mut i, "--vault")));
            }
            "--atlas-dir" => {
                config.atlas_dir = Some(PathBuf::from(value(args, &mut i, "--atlas-dir")));
            }
            "--config" => {
                config.config_path = Some(PathBuf::from(value(args, &mut i, "--config")));
            }
            "--ingest-dir" => {
                config.ingest_dir = Some(PathBuf::from(value(args, &mut i, "--ingest-dir")));
            }
            "--ingest-no-caves" => config.ingest_no_caves = true,
            "--ingest-alias" => {
                let alias = value(args, &mut i, "--ingest-alias");
                let Some((from, to)) = alias.split_once('=') else {
                    die(2, "--ingest-alias must be FROM=TO");
                };
                if from.is_empty() {
                    die(2, "--ingest-alias must be FROM=TO");
                }
                if !xaerotools_server::safe_segment(to) {
                    die(
                        2,
                        &format!(
                            "--ingest-alias: {to:?} is not an accepted world folder name \
                             (letters, digits, spaces and _-.$%()',+&@~, not starting with a dot)"
                        ),
                    );
                }
                config
                    .ingest_aliases
                    .push((from.to_string(), to.to_string()));
            }
            "--ingest-require-token" => config.ingest_require_token = true,
            "--live-poll" => config.live_poll = true,
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--open" => open = true,
            other => {
                eprintln!("unknown arg: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if lan && config.password.is_none() {
        eprintln!(
            "--lan requires --password <pw> or --password-file <path> (everyone on your network could see your map otherwise)"
        );
        std::process::exit(2);
    }
    // The flag exists for a server behind a reverse proxy, and the Host pin,
    // the only guard a password-less server has, passes whatever a proxy
    // forwards as Host: 127.0.0.1.
    if config.ingest_require_token && config.password.is_none() {
        die(
            2,
            "--ingest-require-token means a reverse proxy fronts this server, and a proxied \
             server needs a password: without one, every visitor the proxy forwards is the \
             local user (the whole map, token minting, folder browsing, merge tools). Run \
             `xaerotools serve --password-file <path>` without --lan behind the proxy; the \
             password also turns the tokenless ingest exemption off.",
        );
    }
    if lan {
        eprintln!(
            "LAN mode: password required. Plain HTTP — for access beyond your LAN prefer a VPN like Tailscale."
        );
    }
    let host: std::net::IpAddr = if lan {
        [0, 0, 0, 0].into()
    } else {
        [127, 0, 0, 1].into()
    };
    let chosen = if lan || port_given {
        // Friends and clients already hold this port: moving would leave them
        // talking to whatever owns it now, quite possibly another instance.
        match std::net::TcpListener::bind((host, port)) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => die(
                2,
                &format!(
                    "port {port} is already in use (another XaeroTools?) — stop that program or pass a different --port"
                ),
            ),
            Err(e) => die(2, &format!("cannot listen on port {port}: {e}")),
        }
        port
    } else {
        // If the default port is taken (another instance, another app), walk
        // forward a little instead of failing — double-click must Just Work.
        // Exhausting the range has to say so: falling through to the raw bind
        // error just tells the user "Address already in use" about a port they
        // never picked.
        let last = port.saturating_add(19);
        let chosen = (port..=last)
            .find(|&candidate| std::net::TcpListener::bind((host, candidate)).is_ok())
            .unwrap_or_else(|| {
                die(
                    2,
                    &format!("ports {port}..{last} are all in use — pass --port N"),
                )
            });
        if chosen != port {
            eprintln!("port {port} is busy — using {chosen} instead");
        }
        chosen
    };
    config.bind = (host, chosen).into();
    // Roots persisted in the config file (added via the web UI) count too.
    let config_path = config
        .config_path
        .clone()
        .unwrap_or_else(xaerotools_server::config::default_config_path);
    let persisted_roots = xaerotools_server::config::load(&config_path)
        .map(|c| c.roots)
        .unwrap_or_default();
    if config.roots.is_empty() && persisted_roots.is_empty() {
        config.roots = xaero_scan::default_root_candidates();
        if config.roots.is_empty() {
            // Not fatal: the viewer's first-run screen lets the user point at
            // a folder from the browser, which beats a vanishing console.
            eprintln!(
                "no Xaero data found automatically — add your .minecraft or backup folder in the browser, or pass --root <path>"
            );
        }
        for r in &config.roots {
            eprintln!("auto-detected root: {}", r.display());
        }
    }
    let mut preview_roots = config.roots.clone();
    for r in persisted_roots {
        if !preview_roots.contains(&r) {
            preview_roots.push(r);
        }
    }
    let preview = xaerotools_server::discover_worlds(&preview_roots);
    eprintln!("{} world(s) discovered:", preview.len());
    for w in &preview {
        let regions: usize = 0;
        let _ = regions;
        eprintln!(
            "  {} ({} dims, {} DBs{})",
            w.world.id,
            w.world.dims.len(),
            w.world.databases.len(),
            if w.world.waypoint_files.is_empty() {
                ""
            } else {
                ", waypoints"
            }
        );
    }
    // Under --lan the bind address is 0.0.0.0, which no browser can be sent to.
    let url = format!("http://127.0.0.1:{chosen}");
    eprintln!("XaeroTools listening on {url}");
    if lan {
        match xaerotools_server::lan_ip() {
            Some(ip) => eprintln!(
                "on your network (Wi-Fi/LAN): http://{ip}:{chosen} — over Tailscale, use the address `tailscale ip -4` prints instead"
            ),
            None => eprintln!(
                "could not find this machine's network address — friends use http://<its LAN IP>:{chosen} (ipconfig or `ip addr` shows it)"
            ),
        }
    }
    if open {
        eprintln!("Your map is in the browser — keep this window open while you use it.");
        open_browser(&url);
    }
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => die(1, &format!("tokio runtime: {e}")),
    };
    if let Err(e) = rt.block_on(xaerotools_server::run(config)) {
        die(1, &format!("server error: {e}"));
    }
}

fn open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    let opened = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let opened = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let opened = std::process::Command::new("xdg-open").arg(url).spawn();
    if let Err(e) = opened {
        eprintln!("could not open a browser ({e}) — open {url} yourself");
    }
}

/// The value after a flag, or a usage error when the flag is the last word on
/// the line (`serve --root`) — never an index panic with a backtrace.
pub(crate) fn value(args: &[String], i: &mut usize, flag: &str) -> String {
    *i += 1;
    match args.get(*i) {
        Some(v) => v.clone(),
        None => die(2, &format!("{flag} needs a value (see xaerotools help)")),
    }
}

/// `--password-file`: the first line of the file. Keeps the viewer password
/// off argv, which every local user can read through /proc/<pid>/cmdline.
/// A UTF-8 BOM (Notepad) and trailing blanks (`echo pw > file` in cmd) are
/// not part of it: nobody could type them at the login page.
fn read_password_file(path: &Path) -> String {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        // Not UTF-8: typically a PowerShell 5 `>` redirect, which writes UTF-16.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => die(
            2,
            &format!(
                "--password-file {}: {e} (save it as plain UTF-8 text)",
                path.display()
            ),
        ),
        Err(e) => die(2, &format!("--password-file {}: {e}", path.display())),
    };
    let first = text
        .lines()
        .next()
        .map(|line| line.trim_start_matches('\u{feff}').trim_end());
    match first {
        Some(line) if !line.is_empty() => line.to_string(),
        _ => die(
            2,
            &format!("--password-file {}: first line is empty", path.display()),
        ),
    }
}

/// Print the error and exit — but on a Windows double-click, hold the console
/// first: exiting straight away closes the window before the message can be
/// read, which reads as "the program does nothing".
fn die(code: i32, msg: &str) -> ! {
    eprintln!("{msg}");
    #[cfg(windows)]
    if console_is_ours() {
        eprintln!();
        eprintln!("Press Enter to close this window...");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    std::process::exit(code);
}

/// True when this process is the only one attached to its console — i.e. it
/// was double-clicked, not run from a shell that survives it.
#[cfg(windows)]
fn console_is_ours() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
    }
    let mut ids = [0u32; 2];
    unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 }
}

/// See-through-roof opacities: the values the instance behind this archive
/// runs XaeroPlus with (its own defaults are 150 and 10).
pub(crate) const ROOF_DEFAULT: xaero_core::render::RoofAlpha = xaero_core::render::RoofAlpha {
    obsidian: 95,
    snow: 10,
};

fn render_region_cmd(args: &[String]) {
    let mut input: Option<PathBuf> = None;
    let mut output = PathBuf::from("region.png");
    let mut opts = RenderOpts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" => {
                output = PathBuf::from(value(args, &mut i, "-o"));
            }
            "--cave" => opts.cave_override = Some(i32::MIN),
            "--roof" => opts.roof = Some(ROOF_DEFAULT),
            "--debug-missing" => opts.debug_missing = true,
            other => input = Some(PathBuf::from(other)),
        }
        i += 1;
    }
    let input = input.expect("need a region file");
    let ct = ColorTable::parse(COLORTABLE).expect("embedded color table");
    let bytes = std::fs::read(&input).expect("read region");
    let stream = xaero_core::read_region_container(&bytes).expect("container");
    let dec = xaero_core::decode_region(&stream).expect("decode");
    eprintln!(
        "{}: v{} chunks={} truncated={} palette={} biomes={}",
        input.display(),
        dec.version,
        dec.region.chunks.len(),
        dec.truncated,
        dec.palettes.states.len(),
        dec.palettes.biome_names.len()
    );
    if std::env::var_os("XT_DEBUG").is_some() {
        let mut counts: std::collections::HashMap<&str, usize> = Default::default();
        for (_, chunk) in &dec.region.chunks {
            for tile in chunk.tiles.iter().flatten() {
                for px in &tile.pixels {
                    let name = match px.state {
                        None => "minecraft:grass_block",
                        Some(i) => dec
                            .palettes
                            .state_names
                            .get(i as usize)
                            .map(|s| s.as_str())
                            .unwrap_or("<dangling>"),
                    };
                    *counts.entry(name).or_default() += 1;
                }
            }
        }
        let mut top: Vec<_> = counts.into_iter().collect();
        top.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        for (name, n) in top.iter().take(12) {
            let c = ct.block(name);
            eprintln!(
                "  {n:>8} {name}  rgba={:?} tint={:?} missing={}",
                c.rgba, c.tint, c.missing
            );
        }
    }
    let rgba = xaero_core::render::render_region(&dec, &ct, &opts);
    write_png(&output, &rgba, 512, 512);
    eprintln!("wrote {}", output.display());
}

fn write_png(path: &PathBuf, rgba: &[u8], w: u32, h: u32) {
    let file = std::fs::File::create(path).expect("create png");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().expect("png header");
    writer.write_image_data(rgba).expect("png data");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_file_drops_a_bom_and_trailing_blanks() {
        let dir = std::env::temp_dir().join(format!("xt-pwfile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("password.txt");
        for (text, password) in [
            ("\u{feff}secret\r\n", "secret"),
            ("secret \r\nsecond line", "secret"),
            ("secret\t\r", "secret"),
            (" spaced pw\n", " spaced pw"),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(read_password_file(&file), password, "{text:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
