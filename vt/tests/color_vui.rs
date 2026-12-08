use cranvr_vt::{split_annex_b, BitDepth, ChromaLocation, Decoder, Encoder, EncoderConfig, KEY_EVERY};
use std::{ffi::c_void, ptr, sync::mpsc, time::Duration};

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: *const c_void;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFEqual(a: *const c_void, b: *const c_void) -> u8;
    fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMFormatDescriptionExtension_FullRangeVideo: *const c_void;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: *const c_void,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_length: i32,
        extensions: *const c_void,
        out: *mut *const c_void,
    ) -> i32;
    fn CMFormatDescriptionGetExtension(desc: *const c_void, key: *const c_void) -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVImageBufferColorPrimariesKey: *const c_void;
    static kCVImageBufferTransferFunctionKey: *const c_void;
    static kCVImageBufferYCbCrMatrixKey: *const c_void;
    static kCVImageBufferColorPrimaries_ITU_R_709_2: *const c_void;
    static kCVImageBufferTransferFunction_ITU_R_709_2: *const c_void;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: *const c_void;
    static kCVImageBufferChromaLocationTopFieldKey: *const c_void;
    static kCVImageBufferChromaLocationBottomFieldKey: *const c_void;
    static kCVImageBufferChromaLocation_Left: *const c_void;
    static kCVImageBufferChromaLocation_Center: *const c_void;
}

fn encode_sample_frame(full_range: bool, chroma_location: ChromaLocation, bit_depth: BitDepth) -> (Vec<u8>, Vec<u8>) {
    let (tx, rx) = mpsc::channel();
    let config = EncoderConfig {
        width: 512,
        height: 512,
        fps: 90.0,
        bitrate_bps: 10_000_000,
        full_range,
        strict_rate: false,
        key_every: Some(KEY_EVERY),
        max_qp: None,
        real_time: true,
        chroma_location,
        bit_depth,
    };
    let encoder = Encoder::new(&config, tx).expect("encoder");
    let mut buffer = encoder.pixel_buffer().expect("pixel buffer");
    assert_eq!(buffer.is_10bit(), bit_depth == BitDepth::Ten);
    buffer.with_planes_mut(|y, _, uv, _| {
        if bit_depth == BitDepth::Ten {
            let y10 = (512u16 << 6).to_le_bytes();
            let cb10 = (320u16 << 6).to_le_bytes();
            let cr10 = (768u16 << 6).to_le_bytes();
            for chunk in y.as_chunks_mut::<2>().0 {
                *chunk = y10;
            }
            for chunk in uv.as_chunks_mut::<4>().0 {
                chunk[0..2].copy_from_slice(&cb10);
                chunk[2..4].copy_from_slice(&cr10);
            }
        } else {
            y.fill(128);
            uv.fill(128);
        }
    });
    encoder.encode(&buffer, Duration::ZERO, 1, true).expect("encode");
    drop(encoder);
    let frame = rx.recv().expect("frame");
    (frame.config_nals.expect("parameter sets on IDR"), frame.data)
}

fn assert_bt709_vui(config_nals: &[u8], expected_full_range: bool, expected_chroma: ChromaLocation) {
    let nals = split_annex_b(config_nals);
    let ptrs: Vec<*const u8> = nals.iter().map(|n| n.as_ptr()).collect();
    let sizes: Vec<usize> = nals.iter().map(|n| n.len()).collect();
    unsafe {
        let mut desc = ptr::null();
        let status = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            kCFAllocatorDefault,
            nals.len(),
            ptrs.as_ptr(),
            sizes.as_ptr(),
            4,
            ptr::null(),
            &mut desc,
        );
        assert_eq!(status, 0, "parse HEVC parameter sets: {status}");
        assert!(!desc.is_null());

        let primaries = CMFormatDescriptionGetExtension(desc, kCVImageBufferColorPrimariesKey);
        let transfer = CMFormatDescriptionGetExtension(desc, kCVImageBufferTransferFunctionKey);
        let matrix = CMFormatDescriptionGetExtension(desc, kCVImageBufferYCbCrMatrixKey);
        let full = CMFormatDescriptionGetExtension(desc, kCMFormatDescriptionExtension_FullRangeVideo);

        assert!(!primaries.is_null() && CFEqual(primaries, kCVImageBufferColorPrimaries_ITU_R_709_2) != 0, "missing BT.709 primaries in SPS VUI");
        assert!(!transfer.is_null() && CFEqual(transfer, kCVImageBufferTransferFunction_ITU_R_709_2) != 0, "missing BT.709 transfer in SPS VUI");
        assert!(!matrix.is_null() && CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2) != 0, "missing BT.709 YCbCr matrix in SPS VUI");
        let is_full = !full.is_null() && CFBooleanGetValue(full) != 0;
        assert_eq!(is_full, expected_full_range, "unexpected full-range flag in SPS VUI");

        let expected_loc = match expected_chroma {
            ChromaLocation::Left => kCVImageBufferChromaLocation_Left,
            ChromaLocation::Center => kCVImageBufferChromaLocation_Center,
        };
        let top = CMFormatDescriptionGetExtension(desc, kCVImageBufferChromaLocationTopFieldKey);
        let bottom = CMFormatDescriptionGetExtension(desc, kCVImageBufferChromaLocationBottomFieldKey);
        assert!(!top.is_null() && CFEqual(top, expected_loc) != 0, "unexpected top chroma location for {expected_chroma:?}");
        assert!(!bottom.is_null() && CFEqual(bottom, expected_loc) != 0, "unexpected bottom chroma location for {expected_chroma:?}");

        CFRelease(desc);
    }
}

#[test]
fn hevc_sps_vui_carries_bt709_range_and_chroma_location() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        for full_range in [true, false] {
            for chroma in [ChromaLocation::Left, ChromaLocation::Center] {
                let (config_nals, data) = encode_sample_frame(full_range, chroma, bit_depth);
                assert_bt709_vui(&config_nals, full_range, chroma);
                if bit_depth == BitDepth::Ten && full_range && chroma == ChromaLocation::Center {
                    let (dtx, drx) = mpsc::channel();
                    let mut dec = Decoder::new(&config_nals, vec![(0.5, 0.5)], dtx).expect("10-bit decoder");
                    dec.decode(1, &data).expect("decode 10-bit IDR");
                    let decoded = drx.recv_timeout(Duration::from_secs(2)).expect("decoded 10-bit frame");
                    let s = decoded.samples[0];
                    assert!((i32::from(s.y) - 128).abs() <= 4, "y={}", s.y);
                    assert!((i32::from(s.cb) - 80).abs() <= 4, "cb={}", s.cb);
                    assert!((i32::from(s.cr) - 192).abs() <= 4, "cr={}", s.cr);
                }
            }
        }
    }
}
