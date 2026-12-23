//! Tile-granular merge of two decoded regions.
//!
//! Rules (per plan): the merged region takes every tile present in the
//! preferred ("newer") source; tiles absent there are filled from the other
//! source. Palette indices are region-local, so pixels are remapped into a
//! fresh combined palette (deduplicated on raw bytes).

use std::collections::HashMap;

use crate::model::*;

/// Merges `primary` over `secondary` (primary wins where both have a tile).
/// Returns a region + palettes ready for `encode_region`.
pub fn merge_regions(primary: &DecodedRegion, secondary: &DecodedRegion) -> DecodedRegion {
    let mut out_pal = Palettes::default();
    // Keyed on the raw bytes of the SOURCE palettes, which outlive this call.
    let mut state_dedup: HashMap<&[u8], u32> = HashMap::new();
    let mut biome_dedup: HashMap<&[u8], u32> = HashMap::new();
    let mut primary_map = Remap::new(&primary.palettes);
    let mut secondary_map = Remap::new(&secondary.palettes);

    let mut chunks = Vec::new();
    for cx in 0u8..8 {
        for cz in 0u8..8 {
            // Last-wins chunk views of both sources.
            let pc = primary.region.chunk(cx, cz);
            let sc = secondary.region.chunk(cx, cz);
            if pc.is_none() && sc.is_none() {
                continue;
            }
            let mut tiles: Vec<Option<Tile>> = Vec::with_capacity(16);
            for t in 0..16 {
                let (tile, map) = match pc.and_then(|c| c.tiles[t].as_ref()) {
                    Some(tile) => (Some(tile), &mut primary_map),
                    None => (sc.and_then(|c| c.tiles[t].as_ref()), &mut secondary_map),
                };
                tiles.push(tile.map(|tile| {
                    remap_tile(tile, map, &mut out_pal, &mut state_dedup, &mut biome_dedup)
                }));
            }
            if tiles.iter().all(|t| t.is_none()) {
                continue;
            }
            chunks.push(((cx << 4) | cz, TileChunk { tiles }));
        }
    }

    DecodedRegion {
        version: crate::codec::FormatVersion {
            major: crate::WRITE_MAJOR,
            minor: crate::WRITE_MINOR,
        },
        region: Region { chunks },
        palettes: out_pal,
        truncated: false,
        trailing: 0,
    }
}

/// The tiles of `current` that `previous` does not hold with the same
/// content, as a region over `current`'s palettes (ready to be a
/// `merge_regions` source). Palette indices are region-local, so a reference
/// is compared through the entry it points at — a block state whatever order
/// its keys are in, which changed with Minecraft 26.3 — and the
/// first-appearance bits are ignored: they only record where an entry
/// happened to be spelled out. A reference past the end of its palette cannot
/// be vouched for and counts as a change.
pub fn changed_tiles(previous: &DecodedRegion, current: &DecodedRegion) -> DecodedRegion {
    let mut states: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut biomes: HashMap<Vec<u8>, u32> = HashMap::new();
    let prev_ids = PaletteIds::new(&previous.palettes, &mut states, &mut biomes);
    let cur_ids = PaletteIds::new(&current.palettes, &mut states, &mut biomes);

    let mut chunks = Vec::new();
    for cx in 0u8..8 {
        for cz in 0u8..8 {
            let Some(cc) = current.region.chunk(cx, cz) else {
                continue;
            };
            let pc = previous.region.chunk(cx, cz);
            let tiles: Vec<Option<Tile>> = cc
                .tiles
                .iter()
                .enumerate()
                .map(|(t, tile)| {
                    let tile = tile.as_ref()?;
                    let unchanged = pc
                        .and_then(|c| c.tiles.get(t))
                        .and_then(|p| p.as_ref())
                        .is_some_and(|p| same_tile(p, &prev_ids, tile, &cur_ids));
                    (!unchanged).then(|| tile.clone())
                })
                .collect();
            if tiles.iter().any(|t| t.is_some()) {
                chunks.push(((cx << 4) | cz, TileChunk { tiles }));
            }
        }
    }

    DecodedRegion {
        version: current.version,
        region: Region { chunks },
        palettes: current.palettes.clone(),
        truncated: false,
        trailing: 0,
    }
}

/// Each palette entry's id in a table shared by the two regions being
/// compared: equal ids mean equal entries.
struct PaletteIds {
    states: Vec<u32>,
    biomes: Vec<u32>,
}

impl PaletteIds {
    fn new(
        pal: &Palettes,
        states: &mut HashMap<Vec<u8>, u32>,
        biomes: &mut HashMap<Vec<u8>, u32>,
    ) -> Self {
        fn intern(table: &mut HashMap<Vec<u8>, u32>, entry: Vec<u8>) -> u32 {
            let next = table.len() as u32;
            *table.entry(entry).or_insert(next)
        }
        let order_free = crate::codec::nbt::order_free;
        PaletteIds {
            states: (pal.states.iter())
                .map(|s| intern(states, order_free(s)))
                .collect(),
            biomes: (pal.biomes.iter())
                .map(|b| intern(biomes, b.clone()))
                .collect(),
        }
    }
}

/// Whether two tiles, each read against its own palettes, hold the same map.
fn same_tile(a: &Tile, a_ids: &PaletteIds, b: &Tile, b_ids: &PaletteIds) -> bool {
    const P_FIRST: u32 = P_STATE_NEW | P_BIOME_NEW;
    let same_id = |x: Option<&u32>, y: Option<&u32>| matches!((x, y), (Some(x), Some(y)) if x == y);
    let same_state = |x: Option<u32>, y: Option<u32>| match (x, y) {
        (None, None) => true,
        (Some(x), Some(y)) => same_id(a_ids.states.get(x as usize), b_ids.states.get(y as usize)),
        _ => false,
    };
    let same_biome = |x: Option<BiomeRef>, y: Option<BiomeRef>| match (x, y) {
        (None, None) => true,
        (Some(BiomeRef::Palette(x)), Some(BiomeRef::Palette(y))) => {
            same_id(a_ids.biomes.get(x as usize), b_ids.biomes.get(y as usize))
        }
        _ => false,
    };
    a.interp_version == b.interp_version
        && a.cave_start == b.cave_start
        && a.cave_depth == b.cave_depth
        && a.pixels.len() == b.pixels.len()
        && a.pixels.iter().zip(&b.pixels).all(|(p, q)| {
            p.params & !P_FIRST == q.params & !P_FIRST
                && p.height == q.height
                && p.legacy_height == q.legacy_height
                && p.top_height == q.top_height
                && same_state(p.state, q.state)
                && same_biome(p.biome, q.biome)
                && p.overlays.len() == q.overlays.len()
                && p.overlays.iter().zip(&q.overlays).all(|(o, r)| {
                    o.params & !O_STATE_NEW == r.params & !O_STATE_NEW
                        && o.legacy_opacity == r.legacy_opacity
                        && same_state(o.state, r.state)
                })
        })
}

/// One source's palettes with the output index each entry has been given so
/// far. A region has a few hundred palette entries and a quarter of a million
/// pixels, so the byte-keyed dedup maps are consulted once per entry and
/// every later reference is an array lookup.
struct Remap<'a> {
    src: &'a Palettes,
    states: Vec<Option<u32>>,
    biomes: Vec<Option<u32>>,
}

impl<'a> Remap<'a> {
    fn new(src: &'a Palettes) -> Self {
        Remap {
            src,
            states: vec![None; src.states.len()],
            biomes: vec![None; src.biomes.len()],
        }
    }

    fn state(&mut self, idx: u32, out: &mut Palettes, dedup: &mut HashMap<&'a [u8], u32>) -> u32 {
        let i = idx as usize;
        match self.states.get(i) {
            None => idx, // dangling in a corrupt source: pass through
            Some(Some(mapped)) => *mapped,
            Some(None) => {
                let src = self.src;
                let mapped = *dedup.entry(src.states[i].as_slice()).or_insert_with(|| {
                    out.push_state(src.states[i].clone(), src.state_names[i].clone())
                });
                self.states[i] = Some(mapped);
                mapped
            }
        }
    }

    fn biome(&mut self, idx: u32, out: &mut Palettes, dedup: &mut HashMap<&'a [u8], u32>) -> u32 {
        let i = idx as usize;
        match self.biomes.get(i) {
            None => idx,
            Some(Some(mapped)) => *mapped,
            Some(None) => {
                let src = self.src;
                let mapped = *dedup.entry(src.biomes[i].as_slice()).or_insert_with(|| {
                    out.push_biome(src.biomes[i].clone(), src.biome_names[i].clone())
                });
                self.biomes[i] = Some(mapped);
                mapped
            }
        }
    }
}

/// Copies a tile, rewriting its palette references from its source's palettes
/// into `out`.
fn remap_tile<'a>(
    tile: &Tile,
    map: &mut Remap<'a>,
    out: &mut Palettes,
    state_dedup: &mut HashMap<&'a [u8], u32>,
    biome_dedup: &mut HashMap<&'a [u8], u32>,
) -> Tile {
    let mut tile = tile.clone();
    for px in &mut tile.pixels {
        if let Some(s) = px.state {
            px.state = Some(map.state(s, out, state_dedup));
        }
        for ov in &mut px.overlays {
            if let Some(s) = ov.state {
                ov.state = Some(map.state(s, out, state_dedup));
            }
        }
        if let Some(BiomeRef::Palette(b)) = px.biome {
            px.biome = Some(BiomeRef::Palette(map.biome(b, out, biome_dedup)));
        }
    }
    tile
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{decode_region, encode_region};
    use smallvec::smallvec;

    fn tiny_region(chunk_marker: u8, tile_slot: usize, height: i16, biome: &str) -> DecodedRegion {
        let mut palettes = Palettes::default();
        // one non-grass pixel state: {Name:"minecraft:stone"}
        let mut nbt = vec![0x0A, 0x00, 0x00, 0x08, 0x00, 0x04];
        nbt.extend_from_slice(b"Name");
        nbt.extend_from_slice(&[0x00, 0x0F]);
        nbt.extend_from_slice(b"minecraft:stone");
        nbt.push(0x00);
        let st = palettes.push_state(nbt, "minecraft:stone".into());
        let bi = palettes.push_biome(biome.as_bytes().to_vec(), biome.into());
        let mk_pixel = |first: bool| {
            let h = (height as i32) & 0xFFF;
            let mut params: u32 = P_NOT_GRASS | P_BIOME;
            params |= ((h as u32) & 0xFF) << 12;
            params |= (((h as u32) >> 8) & 0xF) << 25;
            if first {
                params |= P_STATE_NEW | P_BIOME_NEW;
            }
            Pixel {
                params,
                state: Some(st),
                height,
                legacy_height: None,
                top_height: None,
                overlays: smallvec![],
                biome: Some(BiomeRef::Palette(bi)),
            }
        };
        let mut pixels = vec![mk_pixel(true)];
        pixels.extend((1..256).map(|_| mk_pixel(false)));
        let tile = Tile {
            pixels,
            interp_version: 1,
            cave_start: 0,
            cave_depth: 32,
        };
        let mut tiles: Vec<Option<Tile>> = (0..16).map(|_| None).collect();
        tiles[tile_slot] = Some(tile);
        DecodedRegion {
            version: crate::codec::FormatVersion { major: 7, minor: 8 },
            region: Region {
                chunks: vec![(chunk_marker, TileChunk { tiles })],
            },
            palettes,
            truncated: false,
            trailing: 0,
        }
    }

    /// `{Name: <name>, Properties: {<props>}}`, the root entries in the order
    /// older games write them or in the one an 8.8 save is read in.
    fn state(name: &str, props: &[(&str, &str)], name_first: bool) -> Vec<u8> {
        fn text(out: &mut Vec<u8>, s: &str) {
            out.extend((s.len() as u16).to_be_bytes());
            out.extend(s.as_bytes());
        }
        let mut n = vec![0x08];
        text(&mut n, "Name");
        text(&mut n, name);
        let mut p = vec![0x0A];
        text(&mut p, "Properties");
        for (k, v) in props {
            p.push(0x08);
            text(&mut p, k);
            text(&mut p, v);
        }
        p.push(0x00);
        let (first, second) = if name_first { (n, p) } else { (p, n) };
        [&[0x0A, 0, 0][..], &first, &second, &[0]].concat()
    }

    /// A friend's game moves to 26.3 and saves the map it always had: no tile
    /// of it changed, however the block states are spelled now.
    #[test]
    fn a_state_with_its_keys_in_another_order_is_no_change() {
        let with = |raw: Vec<u8>| {
            let mut r = tiny_region(0x00, 0, 64, "minecraft:plains");
            r.palettes.states[0] = raw;
            r
        };
        let snow = |layers, name_first| state("minecraft:snow", &[("layers", layers)], name_first);
        let before = with(snow("1", false));
        assert!(
            changed_tiles(&before, &with(snow("1", true)))
                .region
                .chunks
                .is_empty()
        );
        let deeper = changed_tiles(&before, &with(snow("2", true)));
        assert_eq!(deeper.region.chunks.len(), 1, "a real change still counts");
        // Not NBT at all: compared as it stands.
        assert!(
            changed_tiles(&with(vec![9, 9]), &with(vec![9, 9]))
                .region
                .chunks
                .is_empty()
        );
    }

    #[test]
    fn merge_disjoint_and_conflicting() {
        let a = tiny_region(0x00, 0, 100, "minecraft:plains"); // chunk(0,0) tile 0
        let b = tiny_region(0x00, 1, 50, "minecraft:desert"); // chunk(0,0) tile 1
        let c = tiny_region(0x23, 5, -7, "minecraft:plains"); // chunk(2,3) tile 5

        // a+b: same chunk, disjoint tiles -> both present
        let m = merge_regions(&a, &b);
        let stream = encode_region(&m);
        let d = decode_region(&stream).unwrap();
        assert!(!d.truncated);
        let ch = d.region.chunk(0, 0).unwrap();
        assert!(ch.tiles[0].is_some() && ch.tiles[1].is_some());
        assert_eq!(ch.tiles[0].as_ref().unwrap().pixels[0].height, 100);
        assert_eq!(ch.tiles[1].as_ref().unwrap().pixels[0].height, 50);
        assert_eq!(d.palettes.state_names, vec!["minecraft:stone"]); // deduped
        assert_eq!(
            d.palettes.biome_names,
            vec!["minecraft:plains", "minecraft:desert"]
        );

        // conflict: same chunk+tile, primary wins
        let a2 = tiny_region(0x00, 0, 42, "minecraft:plains");
        let m2 = merge_regions(&a2, &a);
        let d2 = decode_region(&encode_region(&m2)).unwrap();
        assert_eq!(
            d2.region.chunk(0, 0).unwrap().tiles[0]
                .as_ref()
                .unwrap()
                .pixels[0]
                .height,
            42
        );

        // different chunks merge side by side, negative heights survive
        let m3 = merge_regions(&a, &c);
        let d3 = decode_region(&encode_region(&m3)).unwrap();
        assert!(d3.region.chunk(0, 0).is_some());
        assert_eq!(
            d3.region.chunk(2, 3).unwrap().tiles[5]
                .as_ref()
                .unwrap()
                .pixels[0]
                .height,
            -7
        );
    }

    /// A reference past the end of a corrupt source's palette has nothing to
    /// be remapped to: it passes through as the number it was.
    #[test]
    fn dangling_palette_references_pass_through() {
        let mut a = tiny_region(0x00, 0, 100, "minecraft:plains");
        let tile = a.region.chunks[0].1.tiles[0].as_mut().unwrap();
        tile.pixels[1].state = Some(99);
        tile.pixels[2].biome = Some(BiomeRef::Palette(77));
        let b = tiny_region(0x00, 1, 50, "minecraft:desert");
        let m = merge_regions(&a, &b);
        let tile = m.region.chunk(0, 0).unwrap().tiles[0].as_ref().unwrap();
        assert_eq!(tile.pixels[0].state, Some(0));
        assert_eq!(tile.pixels[1].state, Some(99));
        assert_eq!(tile.pixels[2].biome, Some(BiomeRef::Palette(77)));
        assert_eq!(m.palettes.states.len(), 1);
    }

    const STONE: &str = "minecraft:stone";
    const DIRT: &str = "minecraft:dirt";
    const PLAINS: &str = "minecraft:plains";
    const DESERT: &str = "minecraft:desert";

    fn state_nbt(name: &str) -> Vec<u8> {
        let mut nbt = vec![0x0A, 0x00, 0x00, 0x08, 0x00, 0x04];
        nbt.extend_from_slice(b"Name");
        nbt.extend_from_slice(&(name.len() as u16).to_be_bytes());
        nbt.extend_from_slice(name.as_bytes());
        nbt.push(0x00);
        nbt
    }

    /// One tile (chunk 0,0, slot 0) of alternating stone and dirt columns over
    /// plains then desert, with a dirt overlay on pixel 5 — the same map
    /// whatever order the palettes list those entries in. `first_bits` flags
    /// first appearances the way a file that spells the entries out in this
    /// tile does; without it the tile reads as one placed later in a file.
    fn mixed_region(states: [&str; 2], biomes: [&str; 2], first_bits: bool) -> DecodedRegion {
        let mut palettes = Palettes::default();
        for s in states {
            palettes.push_state(state_nbt(s), s.into());
        }
        for b in biomes {
            palettes.push_biome(b.as_bytes().to_vec(), b.into());
        }
        let state = |name: &str| states.iter().position(|s| *s == name).unwrap() as u32;
        let biome = |name: &str| biomes.iter().position(|b| *b == name).unwrap() as u32;
        let pixels = (0..256)
            .map(|i| {
                let mut params = P_NOT_GRASS | P_BIOME | (64 << 12);
                if first_bits && i <= 1 {
                    params |= P_STATE_NEW;
                }
                if first_bits && (i == 0 || i == 128) {
                    params |= P_BIOME_NEW;
                }
                let overlays = if i == 5 {
                    params |= P_HAS_OVERLAYS;
                    smallvec![Overlay {
                        params: O_NOT_WATER | (15 << 11),
                        state: Some(state(DIRT)),
                        legacy_opacity: None,
                    }]
                } else {
                    smallvec![]
                };
                Pixel {
                    params,
                    state: Some(state(if i % 2 == 0 { STONE } else { DIRT })),
                    height: 64,
                    legacy_height: None,
                    top_height: None,
                    overlays,
                    biome: Some(BiomeRef::Palette(biome(if i < 128 {
                        PLAINS
                    } else {
                        DESERT
                    }))),
                }
            })
            .collect();
        let mut tiles: Vec<Option<Tile>> = (0..16).map(|_| None).collect();
        tiles[0] = Some(Tile {
            pixels,
            interp_version: 1,
            cave_start: 0,
            cave_depth: 32,
        });
        DecodedRegion {
            version: crate::codec::FormatVersion { major: 7, minor: 8 },
            region: Region {
                chunks: vec![(0x00, TileChunk { tiles })],
            },
            palettes,
            truncated: false,
            trailing: 0,
        }
    }

    fn first_tile_mut(dr: &mut DecodedRegion) -> &mut Tile {
        dr.region.chunks[0].1.tiles[0].as_mut().unwrap()
    }

    #[test]
    fn changed_tiles_ignores_palette_order_and_first_appearance_bits() {
        let a = mixed_region([STONE, DIRT], [PLAINS, DESERT], true);
        let b = mixed_region([DIRT, STONE], [DESERT, PLAINS], false);
        // The same map: the encoder, which renumbers palettes, cannot tell
        // them apart either.
        assert_eq!(encode_region(&a), encode_region(&b));
        assert!(changed_tiles(&a, &b).region.chunks.is_empty());
        assert!(changed_tiles(&b, &a).region.chunks.is_empty());
        assert!(changed_tiles(&a, &a).region.chunks.is_empty());
    }

    #[test]
    fn changed_tiles_compares_entries_not_indices() {
        let a = mixed_region([STONE, DIRT], [PLAINS, DESERT], true);
        // Same indices, but they now name the other block and biome.
        let mut swapped = a.clone();
        swapped.palettes = mixed_region([DIRT, STONE], [DESERT, PLAINS], true).palettes;
        let d = changed_tiles(&a, &swapped);
        assert!(d.region.chunk(0, 0).unwrap().tiles[0].is_some());

        // A reference past the end of its palette is never "unchanged", even
        // when both sides carry the same number.
        let (mut p, mut q) = (a.clone(), a.clone());
        first_tile_mut(&mut p).pixels[2].state = Some(99);
        first_tile_mut(&mut q).pixels[2].state = Some(99);
        assert!(!changed_tiles(&p, &q).region.chunks.is_empty());
    }

    #[test]
    fn changed_tiles_keeps_only_new_and_changed_tiles() {
        let mut previous = mixed_region([STONE, DIRT], [PLAINS, DESERT], true);
        let mut current = mixed_region([DIRT, STONE], [DESERT, PLAINS], false);
        // A second chunk both sides hold unchanged, and a tile only the
        // previous copy has.
        let same = previous.region.chunks[0].1.clone();
        previous.region.chunks.push((0x11, same.clone()));
        current
            .region
            .chunks
            .push((0x11, same_under(&current, &same)));
        previous.region.chunks[0].1.tiles[9] = previous.region.chunks[0].1.tiles[0].clone();
        // One pixel re-observed, one tile newly mapped.
        first_tile_mut(&mut current).pixels[7].height = 70;
        current.region.chunks[0].1.tiles[3] = current.region.chunks[0].1.tiles[0].clone();

        let d = changed_tiles(&previous, &current);
        assert_eq!(d.region.chunks.len(), 1, "the unchanged chunk is left out");
        let ch = d.region.chunk(0, 0).unwrap();
        let present: Vec<usize> = (0..16).filter(|&t| ch.tiles[t].is_some()).collect();
        assert_eq!(present, vec![0, 3]);
        assert_eq!(d.palettes, current.palettes);

        // As a merge source over the previous copy, the changed pixel wins and
        // the tile only the previous copy had survives.
        let m = merge_regions(&d, &previous);
        let mc = m.region.chunk(0, 0).unwrap();
        assert_eq!(mc.tiles[0].as_ref().unwrap().pixels[7].height, 70);
        assert!(mc.tiles[9].is_some());
    }

    /// `chunk`, written against `previous`'s palettes, re-indexed into
    /// `current`'s (both list the same entries).
    fn same_under(current: &DecodedRegion, chunk: &TileChunk) -> TileChunk {
        let swap_state = |s: u32| {
            let name = [STONE, DIRT][s as usize];
            current
                .palettes
                .state_names
                .iter()
                .position(|n| n == name)
                .unwrap() as u32
        };
        let swap_biome = |b: u32| {
            let name = [PLAINS, DESERT][b as usize];
            current
                .palettes
                .biome_names
                .iter()
                .position(|n| n == name)
                .unwrap() as u32
        };
        let mut out = chunk.clone();
        for tile in out.tiles.iter_mut().flatten() {
            for px in &mut tile.pixels {
                px.state = px.state.map(swap_state);
                px.biome = px
                    .biome
                    .map(|BiomeRef::Palette(b)| BiomeRef::Palette(swap_biome(b)));
                for ov in &mut px.overlays {
                    ov.state = ov.state.map(swap_state);
                }
            }
        }
        out
    }
}
