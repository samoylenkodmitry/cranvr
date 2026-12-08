use cranvr_proto::eac::{
    all_bands, band_count, band_rows, band_uv_range, band_y_range, decode_r11_eac_block, uv_byte_len, uv_tex_size, y_byte_len, y_tex_size,
    EacHeader, EacMirror, PackInput, StripPacker, UnpackError,
};

#[test]
fn odd_stereo_geometry_matches_eac_block_alignment() {
    assert_eq!(y_tex_size(2496, 1306), (2496, 1308));
    assert_eq!(uv_tex_size(2496, 1306), (1248, 656));
    assert_eq!(y_byte_len(2496, 1306), 624 * 327 * 8);
    assert_eq!(uv_byte_len(2496, 1306), 312 * 164 * 16);
    assert_eq!(band_rows(1306), 32);
    assert_eq!(band_count(1306), 41);
    assert_eq!(all_bands(1306), (1_u64 << 41) - 1);
}

#[test]
fn keyframe_xor_delta_and_multi_slot_recycling_reconstruct_bit_exact() {
    let (w, h) = (320, 1306);
    let y_len = y_byte_len(w, h);
    let uv_len = uv_byte_len(w, h);

    // Frame 0: patterned smooth blocks (compressible by LZ4).
    let mut y0 = vec![0x2A_u8; y_len];
    let uv0 = vec![0x80_u8; uv_len];
    for (i, b) in y0.iter_mut().enumerate().step_by(8) {
        *b = (i / 64) as u8;
    }

    let mut packer = StripPacker::new();
    let mut wire = Vec::new();
    packer
        .pack(
            &PackInput { width: w, height: h, seq: 10, key: true, full_range: true, deadzone_tol: 8, dirty_bands: all_bands(h), y_src: &y0, uv_src: &uv0 },
            &mut wire,
        )
        .unwrap();
    let (hdr0, _) = EacHeader::parse(&wire).unwrap();
    assert!(hdr0.key);
    assert!(hdr0.strip_lz4_mask != 0, "patterned frame should compress with LZ4");
    assert!(wire.len() < y_len + uv_len);

    let mut mirror = EacMirror::new();
    // Delta before keyframe is refused with NeedKeyFrame.
    let mut bad_wire = wire.clone();
    bad_wire[4] &= !1;
    let mut slot0_y = vec![0_u8; y_len];
    let mut slot0_uv = vec![0_u8; uv_len];
    assert_eq!(mirror.apply(&bad_wire, 0, &mut slot0_y, &mut slot0_uv), Err(UnpackError::NeedKeyFrame));

    let applied0 = mirror.apply(&wire, 0, &mut slot0_y, &mut slot0_uv).unwrap();
    assert_eq!((applied0.seq, applied0.key, applied0.dirty_bands), (10, true, all_bands(h)));
    assert_eq!(slot0_y, y0);
    assert_eq!(slot0_uv, uv0);

    // Frame 1: modify only band 3 and band 40 (last partial band 1280..1306), write into slot 1.
    let mut y1 = y0.clone();
    let mut uv1 = uv0.clone();
    let dirty1 = (1_u64 << 3) | (1_u64 << 40);
    for band in [3, 40] {
        for b in &mut y1[band_y_range(w, h, band)] {
            *b ^= 0x5C;
        }
        for b in &mut uv1[band_uv_range(w, h, band)] {
            *b ^= 0xA3;
        }
    }
    let y_xor1: Vec<u8> = y0.iter().zip(&y1).map(|(a, b)| a ^ b).collect();
    let uv_xor1: Vec<u8> = uv0.iter().zip(&uv1).map(|(a, b)| a ^ b).collect();
    packer
        .pack(
            &PackInput { width: w, height: h, seq: 11, key: false, full_range: true, deadzone_tol: 8, dirty_bands: dirty1, y_src: &y_xor1, uv_src: &uv_xor1 },
            &mut wire,
        )
        .unwrap();
    let mut slot1_y = vec![0_u8; y_len];
    let mut slot1_uv = vec![0_u8; uv_len];
    let applied1 = mirror.apply(&wire, 1, &mut slot1_y, &mut slot1_uv).unwrap();
    assert_eq!(applied1.dirty_bands, dirty1);
    assert_eq!(slot1_y, y1);
    assert_eq!(slot1_uv, uv1);

    // Frame 2: modify only band 20, reuse slot 0 -> must also receive band 3 and 40 from frame 1!
    let mut y2 = y1.clone();
    let uv2 = uv1.clone();
    let dirty2 = 1_u64 << 20;
    for b in &mut y2[band_y_range(w, h, 20)] {
        *b ^= 0x19;
    }
    let y_xor2: Vec<u8> = y1.iter().zip(&y2).map(|(a, b)| a ^ b).collect();
    let uv_xor2: Vec<u8> = uv1.iter().zip(&uv2).map(|(a, b)| a ^ b).collect();
    packer
        .pack(
            &PackInput { width: w, height: h, seq: 12, key: false, full_range: true, deadzone_tol: 12, dirty_bands: dirty2, y_src: &y_xor2, uv_src: &uv_xor2 },
            &mut wire,
        )
        .unwrap();
    let applied2 = mirror.apply(&wire, 0, &mut slot0_y, &mut slot0_uv).unwrap();
    assert_eq!(applied2.dirty_bands, dirty2);
    assert_eq!(slot0_y, y2);
    assert_eq!(slot0_uv, uv2);

    // Sequence gap on delta returns NeedKeyFrame.
    packer
        .pack(
            &PackInput { width: w, height: h, seq: 14, key: false, full_range: true, deadzone_tol: 8, dirty_bands: 0, y_src: &vec![0; y_len], uv_src: &vec![0; uv_len] },
            &mut wire,
        )
        .unwrap();
    assert_eq!(mirror.apply(&wire, 0, &mut slot0_y, &mut slot0_uv), Err(UnpackError::NeedKeyFrame));
}

#[test]
fn incompressible_strip_falls_back_to_raw_without_expanding() {
    let (w, h) = (64, 128);
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state & 0xFF) as u8
    };
    let y: Vec<u8> = (0..y_byte_len(w, h)).map(|_| next()).collect();
    let uv: Vec<u8> = (0..uv_byte_len(w, h)).map(|_| next()).collect();

    let mut packer = StripPacker::new();
    let mut wire = Vec::new();
    packer
        .pack(
            &PackInput { width: w, height: h, seq: 0, key: true, full_range: false, deadzone_tol: 0, dirty_bands: all_bands(h), y_src: &y, uv_src: &uv },
            &mut wire,
        )
        .unwrap();
    let (hdr, _) = EacHeader::parse(&wire).unwrap();
    assert_eq!(hdr.strip_lz4_mask, 0);
    assert_eq!(wire.len(), cranvr_proto::eac::HEADER_LEN + y.len() + uv.len());

    let mut mirror = EacMirror::new();
    let mut dy = vec![0; y.len()];
    let mut duv = vec![0; uv.len()];
    mirror.apply(&wire, 0, &mut dy, &mut duv).unwrap();
    assert_eq!((dy, duv), (y, uv));
}

#[test]
fn reference_r11_eac_decoder_hits_exact_black_white_and_neutral_chroma() {
    // Table 6: {-4, -7, -8, -11, 3, 6, 7, 10}.
    // base=0, mult=0, tbl=6, all idx=0 (-4) -> 0*8 + 4 - 4 = 0 exact.
    assert_eq!(decode_r11_eac_block([0, 6, 0, 0, 0, 0, 0, 0]), [0; 16]);
    // base=128, mult=0, tbl=6, all idx=0 (-4) -> 128*8 + 4 - 4 = 1024 exact neutral chroma.
    assert_eq!(decode_r11_eac_block([128, 6, 0, 0, 0, 0, 0, 0]), [1024; 16]);
    // base=255, mult=0, tbl=6, all idx=4 (+3, 0x924924924924) -> 255*8 + 4 + 3 = 2047 exact white.
    assert_eq!(decode_r11_eac_block([255, 6, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24]), [2047; 16]);
    // Table 13: {-1, -2, -3, -10, 0, 1, 2, 9}. base=10, mult=0, idx=4 -> 84 exact.
    assert_eq!(decode_r11_eac_block([10, 13, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24]), [84; 16]);
}
