//! Corner-case tests for in-place AVCC to Annex-B conversion.

use cranvr_vt::{avcc_to_annex_b, avcc_to_annex_b_in_place};

fn reference_avcc_to_annex_b(avcc: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + 4 <= avcc.len() {
        let n = u32::from_be_bytes([avcc[off], avcc[off + 1], avcc[off + 2], avcc[off + 3]]) as usize;
        off += 4;
        if n == 0 || off + n > avcc.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[off..off + n]);
        off += n;
    }
    out
}

#[test]
fn in_place_conversion_matches_reference_across_corner_cases() {
    let cases: &[&[u8]] = &[
        &[],
        &[0, 0, 1],
        &[0, 0, 0, 0, 0xaa],
        &[0, 0, 0, 5, 0x40, 0x01],
        &[0xff, 0xff, 0xff, 0xff, 0x40],
        &[0, 0, 0, 2, 0x40, 0x01, 0, 0, 0, 1, 0x42],
        &[0, 0, 0, 2, 0x40, 0x01, 0, 0, 0],
        &[0, 0, 0, 2, 0x40, 0x01, 0, 0, 0, 0, 0x42],
        &[0, 0, 0, 2, 0x40, 0x01, 0, 0, 0, 9, 0x42, 0x43],
    ];
    for &case in cases {
        let expected = reference_avcc_to_annex_b(case);
        assert_eq!(avcc_to_annex_b(case), expected, "slice case {case:02x?}");
        let mut buf = case.to_vec();
        avcc_to_annex_b_in_place(&mut buf);
        assert_eq!(buf, expected, "in-place case {case:02x?}");
    }
}
