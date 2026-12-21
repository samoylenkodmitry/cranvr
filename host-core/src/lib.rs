//! Platform-independent host logic shared by the Mac host (`cranvr-host`) and the Linux/CranOS
//! host (`cranvr-nvenc-host`).

pub mod app_model;
pub mod bitrate;
pub mod capture_source;
pub mod client_capture;
pub mod cutout;
pub mod game_pace;
pub mod hand_controller;
pub mod hand_interaction;
pub mod host_menu;
pub mod launch;
pub mod ltr;
pub mod mp4_mux;
pub mod openvr;
pub mod pages;
pub mod pose;
pub mod recommend;
pub mod window_geometry;

pub use app_model::{
    same_program, setup_plan, AddedGame, AppModel, AppSettings, Connection, GameEntry,
    HeadsetInfo, HostPlatform, InputDevice, MicrophoneSource, NativeStatus, PairedHeadset,
    PendingProgress, PendingRequest, PendingView, PermissionKind, Reading, RecordingControls,
    SetupProgress, SetupState, SetupStep, SteamState, Unreadable, UsbDownload, UsbStatus,
};
pub use bitrate::{
    desktop_bitrate_bps, CROP_RECORD_BITRATE_BPS, CROP_RECORD_FPS, DEFAULT_DESKTOP_BITRATE_BPS,
    MAX_DESKTOP_BITRATE_BPS, MIN_DESKTOP_BITRATE_BPS, SCREEN_SHARE_BITRATE_BPS, SCREEN_SHARE_FPS,
    SCREEN_SHARE_HEIGHT, SCREEN_SHARE_WIDTH,
};
pub use capture_source::{parse_crop_subject, CaptureSource, ResolvedCaptureSource};
pub use client_capture::{CaptureNotice, ClientCaptureReceiver};
pub use cutout::{
    cut_from_bgra, cut_from_nv12, cut_from_packed, cut_with_budget, encode_png_rgba,
    free_output_path, local_timestamp, movies_dir, save_bgra_png, save_packed_png, save_png,
    screenshots_dir, CutoutOutput, PackedImage, PixelFormat, MAX_CUTOUT_DIM, MAX_CUTOUT_PNG_BYTES,
};
pub use host_menu::{
    build_desktop_page, build_record_page, build_stream_page, DesktopPageState, DesktopWindowEntry,
    RecordPageState, StreamPageState,
};
pub use launch::{detect_game_engine, known_vr_app, KnownVrApp, KNOWN_VR_APPS};
pub use mp4_mux::{Mp4Muxer, Mp4Summary, Mp4VideoCodec, Mp4Writer};
pub use window_geometry::{
    clip_to_display, crop_rect_for_capture, format_title, is_liftable, locate_window, pick_at,
    ClippedBounds, DisplayRect, Rect, WindowInfo, MAX_LIFT_WIDTH_FRACTION, MIN_LIFT_POINTS,
};
