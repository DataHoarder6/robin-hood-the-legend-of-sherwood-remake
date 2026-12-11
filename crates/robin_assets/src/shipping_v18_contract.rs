//! Frozen VQ shipping-codec contract (datadir v18 and later: v17 codec
//! generation, currently carried by datadir v25 / mission v16).
//!
//! The converter (`convert_datadir`) writes one `sprite_codec` blob per RHS
//! chunk; the runtime decodes it at mission install. This module pins the
//! *whole* path: the encoded bitstream, the wire bytes that carry it, the
//! materialized tile grids, the exact RGB565 pixels those grids expand to,
//! and the simulation opacity hash computed from those pixels. A change to
//! any link in that chain must bump the shipping magic and regenerate data —
//! it must not silently change what a player sees or what the simulation
//! hit-tests.
//!
//! The older `shipping_v16_contract.rs` / `shipping_v25_contract.rs` files
//! pin the container layouts. This file pins the VQ payload they carry.
use super::*;
use crate::frame_holder::{FrameDictionary, SHADOW_KEY, TRANSPARENT_COLOR_16};
use crate::sprite_codec::{SpriteGrid, encode_grids_shipping};
use robin_engine_types::PixelOpacityLookup;
use sha2::{Digest, Sha256};
use std::sync::Arc;

const ALPHABET: u16 = 8;
/// 8x4 pixels = 2x4 VQ tiles, the shape of a small character frame.
const WIDTH: u16 = 8;
const HEIGHT: u16 = 4;
const BASE_GRID: [u16; 8] = [1, 2, 3, 1, 2, 3, 4, 4];
const VARIANT_GRID: [u16; 8] = [1, 2, 3, 1, 2, 5, 4, 4];
const SECOND_VARIANT_GRID: [u16; 8] = [1, 2, 3, 1, 6, 5, 4, 4];

const BASE_RHS: &str = "Characters/Frozen00.rhs";
const VARIANT_RHS: &str = "Characters/Frozen01.rhs";
const SECOND_RHS: &str = "Characters/Frozen02.rhs";

fn grid(indices: &[u16]) -> SpriteGrid<'_> {
    SpriteGrid {
        cols: WIDTH / 4,
        rows: HEIGHT,
        indices,
    }
}

/// Synthetic dictionary: entry 0 is transparent, entry 4 is the shadow key,
/// the rest are distinct opaque RGB565 colors. `from_raw` applies the same
/// near-transparent fixup the real bank uses, so pixel expansion here follows
/// the production path exactly.
fn dictionary() -> FrameDictionary {
    let colors: [[u16; 4]; ALPHABET as usize] = [
        [TRANSPARENT_COLOR_16; 4],
        [0xf800; 4], // red
        [0x07e0; 4], // near-transparent green; from_raw rewrites it
        [0x001f; 4], // blue
        [SHADOW_KEY; 4],
        [0xffff; 4],
        [0x0000; 4],
        [0x8400; 4],
    ];
    FrameDictionary::from_raw(ALPHABET, colors.into_iter().flatten().collect())
}

fn frozen_chunks() -> Vec<SpriteVqChunk> {
    let base_blob = encode_grids_shipping(
        ALPHABET,
        &[grid(&BASE_GRID)],
        Some(&[None]),
        Some(&[None]),
        &[None],
    )
    .unwrap();
    let variant_blob = encode_grids_shipping(
        ALPHABET,
        &[grid(&VARIANT_GRID)],
        Some(&[Some(&BASE_GRID)]),
        Some(&[None]),
        &[None],
    )
    .unwrap();
    let second_blob = encode_grids_shipping(
        ALPHABET,
        &[grid(&SECOND_VARIANT_GRID)],
        Some(&[Some(&BASE_GRID)]),
        Some(&[Some(&VARIANT_GRID)]),
        &[None],
    )
    .unwrap();
    vec![
        SpriteVqChunk {
            rhs: BASE_RHS.into(),
            base_rhs: None,
            base2_rhs: String::new(),
            alphabet: ALPHABET,
            sprite_ids: vec![0],
            base_ids: vec![None],
            base2_ids: Vec::new(),
            self_refs: false,
            blob: base_blob,
        },
        SpriteVqChunk {
            rhs: VARIANT_RHS.into(),
            base_rhs: Some(BASE_RHS.into()),
            base2_rhs: String::new(),
            alphabet: ALPHABET,
            sprite_ids: vec![1],
            base_ids: vec![Some(0)],
            base2_ids: Vec::new(),
            self_refs: false,
            blob: variant_blob,
        },
        SpriteVqChunk {
            rhs: SECOND_RHS.into(),
            base_rhs: Some(BASE_RHS.into()),
            base2_rhs: VARIANT_RHS.into(),
            alphabet: ALPHABET,
            sprite_ids: vec![2],
            base_ids: vec![Some(0)],
            base2_ids: vec![Some(1)],
            self_refs: false,
            blob: second_blob,
        },
    ]
}

fn chunk_mission(chunk: &SpriteVqChunk) -> ShippingMission {
    ShippingMission::from_payload(ShippingMissionPayload {
        sprite_bank: Some(ShippingSpriteBank {
            signature: 17,
            dictionaries: vec![dictionary()],
            sprite_count: 3,
            sprites: vec![(
                chunk.sprite_ids[0],
                ShippingSprite {
                    width: WIDTH,
                    height: HEIGHT,
                    // Rows ship without packed words; the blob is the payload.
                    dictionary_index: 0,
                    packed_data: Arc::new(Vec::new()),
                    raster: None,
                },
            )],
            vq_chunks: vec![chunk.clone()],
            rle_jxl_chunks: Vec::new(),
        }),
        ..ShippingMissionPayload::default()
    })
}

/// Navigate the shipped wire: native bitcode -> zstd -> decode -> merge ->
/// materialize, in reverse fetch order so the fixpoint loop must resolve the
/// star-2 dependencies.
fn shipped_materialized_bank() -> ShippingSpriteBank {
    let mut merged = ShippingMission::default();
    for chunk in frozen_chunks().into_iter().rev() {
        let mission = chunk_mission(&chunk);
        let encoded = encode_mission_native(&mission);
        assert_eq!(&encoded[..8], &SHIPPING_MISSION_MAGIC);
        assert_eq!(&encoded[8..12], &SHIPPING_MISSION_VERSION.to_le_bytes());
        let compressed = zstd_compress_with_window(&encoded, 30).unwrap();
        merged
            .merge_part(decode_mission_compressed(&compressed).unwrap())
            .unwrap();
    }
    let bank = merged.sprite_bank.as_mut().unwrap();
    bank.materialize_vq_chunks(&BTreeMap::new()).unwrap();
    bank.clone()
}

/// Header the VQ wire digest below was blessed under. The live header is
/// asserted here and pinned field by field by the mission layout contract
/// (`shipping_v16_contract`); normalizing it keeps this digest about the VQ
/// payload framing instead of invalidating it on every mission version bump.
const VQ_WIRE_DIGEST_HEADER: [u8; 12] = *b"RHMISN15\x0f\0\0\0";

#[test]
fn shipping_vq_blob_and_wire_bytes_are_frozen() {
    let chunks = frozen_chunks();
    let mut blob_hash = Sha256::new();
    let mut wire_hash = Sha256::new();
    for chunk in &chunks {
        blob_hash.update((chunk.blob.len() as u64).to_le_bytes());
        blob_hash.update(&chunk.blob);
        let mut encoded = encode_mission_native(&chunk_mission(chunk));
        assert_eq!(&encoded[..8], &SHIPPING_MISSION_MAGIC);
        assert_eq!(&encoded[8..12], &SHIPPING_MISSION_VERSION.to_le_bytes());
        encoded[..12].copy_from_slice(&VQ_WIRE_DIGEST_HEADER);
        wire_hash.update((encoded.len() as u64).to_le_bytes());
        wire_hash.update(&encoded);
    }
    let blob_digest: [u8; 32] = blob_hash.finalize().into();
    let wire_digest: [u8; 32] = wire_hash.finalize().into();
    assert_eq!(
        blob_digest,
        [
            10, 146, 22, 16, 245, 87, 166, 161, 195, 132, 21, 246, 38, 236, 55, 60, 234, 100, 22,
            64, 245, 118, 44, 6, 68, 243, 135, 185, 127, 165, 65, 78
        ]
    );
    assert_eq!(
        wire_digest,
        [
            247, 33, 96, 123, 60, 247, 87, 11, 78, 152, 0, 225, 181, 56, 254, 103, 116, 166, 172,
            222, 177, 18, 60, 127, 103, 103, 60, 195, 84, 242, 184, 143
        ]
    );
}

#[test]
fn shipping_vq_materializes_exact_grids_pixels_and_simulation_hash() {
    let bank = shipped_materialized_bank();
    assert!(bank.vq_chunks.is_empty());
    let expected: [[u16; 8]; 3] = [BASE_GRID, VARIANT_GRID, SECOND_VARIANT_GRID];
    let dict = dictionary();
    let mut pixels = BTreeMap::<u32, Vec<u16>>::new();
    let mut pixels_hash = Sha256::new();
    for (id, grid) in expected.iter().enumerate() {
        let id = id as u32;
        let row = &bank
            .sprites
            .iter()
            .find(|(sprite_id, _)| *sprite_id == id)
            .unwrap()
            .1;
        assert_eq!(row.packed_data.as_slice(), grid);
        let expanded: Vec<u16> = grid
            .iter()
            .flat_map(|&index| dict.lookup_pixels(index).iter().copied())
            .collect();
        assert_eq!(expanded.len(), usize::from(WIDTH) * usize::from(HEIGHT));
        pixels_hash.update(id.to_le_bytes());
        pixels_hash.update(bytemuck::cast_slice::<u16, u8>(&expanded));
        pixels.insert(id, expanded);
    }
    let pixels_digest: [u8; 32] = pixels_hash.finalize().into();
    assert_eq!(
        pixels_digest,
        [
            133, 88, 142, 30, 233, 15, 202, 55, 181, 1, 34, 129, 89, 76, 234, 77, 136, 136, 102,
            246, 115, 190, 92, 50, 21, 123, 80, 252, 12, 174, 89, 232
        ]
    );

    // Simulation only observes opacity classes: transparent vs opaque, and
    // shadow vs ordinary (under both blue-pixel interpretations). Hash those
    // classes with the same canonical layout the engine uses.
    struct FrozenPixels {
        pixels: BTreeMap<u32, Vec<u16>>,
        shadow_color: u16,
    }
    impl PixelOpacityLookup for FrozenPixels {
        fn sprite_dimensions(&self, bank_id: u32) -> Option<(u16, u16)> {
            self.pixels.get(&bank_id).map(|_| (WIDTH, HEIGHT))
        }
        fn is_pixel_opaque(&self, bank_id: u32, x: u16, y: u16, blue_pixels_are_in: bool) -> bool {
            let pixels = &self.pixels[&bank_id];
            let index = usize::from(y) * usize::from(WIDTH) + usize::from(x);
            let pixel = pixels[index];
            pixel != TRANSPARENT_COLOR_16 && (blue_pixels_are_in || pixel != self.shadow_color)
        }
    }
    let frozen = FrozenPixels {
        pixels,
        shadow_color: dict.shadow_color(),
    };
    let simulation_hash = frozen.simulation_opacity_sha256(&[0, 1, 2]);
    assert_eq!(
        simulation_hash,
        [
            206, 120, 201, 6, 48, 12, 98, 208, 131, 118, 15, 146, 236, 20, 201, 168, 63, 108, 199,
            140, 98, 185, 31, 170, 29, 12, 127, 115, 201, 138, 23, 5
        ]
    );
}
