//! Linux and CranOS VR streaming host backed by the isolated NVENC worker and `cranvr-proto`.

pub mod annex_b;
pub mod audio_receiver;
pub mod capture_controller;
pub mod console_menu;
pub mod cranos_nvenc;
pub mod desktop_backend;
pub mod desktop_stream;
pub mod identity_file;
pub mod launcher;
pub mod nvenc_client;
pub mod nvenc_desktop_encoder;
pub mod runtime_link;
pub mod slot_receiver;
pub mod stream_server;
pub mod vr_bus_client;

pub use annex_b::{CodecKind, ParameterSets, SplitResult};
pub use audio_receiver::{
    AudioReceiver, AUDIO_BYTES_PER_FRAME, AUDIO_CHANNELS, AUDIO_FRAMES_PER_DATAGRAM,
    AUDIO_SAMPLE_RATE,
};
pub use capture_controller::{CaptureController, EncodedVideoUnit};
pub use console_menu::{build_menu_json, handle_console_request, send_menu, ConsoleStatus};
pub use cranos_nvenc::{
    resolve_virtgpu_res_handle, CranosNvencClient, CranosNvencHello, CranosTransport, RawDeviceIo,
    STATUS_STALE_SLOT,
};
pub use desktop_backend::{
    DesktopBackend, DesktopEncoder, DesktopEncoderConfig, DesktopFrame, MicrophoneSink,
};
pub use desktop_stream::DesktopSession;
pub use identity_file::load_or_create_identity;
pub use nvenc_client::{
    EncodeOutput, NvencClient, NvencCodec, NvencError, NvencFormat, NvencInit, NvencSession,
    NvencSlot, OP_CLOSE_SESSION, OP_ENCODE_SHM_SLOT, OP_REGISTER_SHM_SLOT,
};
pub use nvenc_desktop_encoder::NvencDesktopEncoder;
pub use runtime_link::{GameEvent, GameFrame, GameHaptic, RuntimeError, RuntimeLink};
pub use slot_receiver::{
    send_slot_clear, send_slot_fd, send_slot_resource, send_slot_unregister, SlotReceiver,
    MAX_SLOTS,
};
pub use stream_server::{
    accept_one_draining_runtime, run_desktop_only_loop, run_session_loop, AudioSlot, HostConfig,
    SessionOutcome, SessionStats, StreamError, StreamServer,
};
