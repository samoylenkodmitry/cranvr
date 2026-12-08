use cranvr_vt::{split_annex_b, ChromaLocation, Encoder, EncoderConfig, KEY_EVERY};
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

fn encode_config_nals(full_range: bool, chroma_location: ChromaLocation) -> Vec<u8> {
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
    };
    let encoder = Encoder::new(&config, tx).expect("encoder");
    let mut buffer = encoder.pixel_buffer().expect("pixel buffer");
    buffer.with_planes_mut(|y, _, uv, _| {
        y.fill(128);
        uv.fill(128);
    });
    encoder.encode(&buffer, Duration::ZERO, 1, true).expect("encode");
    drop(encoder);
    rx.recv().expect("frame").config_nals.expect("parameter sets on IDR")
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
    for full_range in [true, false] {
        for chroma in [ChromaLocation::Left, ChromaLocation::Center] {
            assert_bt709_vui(&encode_config_nals(full_range, chroma), full_range, chroma);
        }
    }
}
