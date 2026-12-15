//! Linux and CranOS VR streaming host backed by the isolated NVENC worker and `cranvr-proto`.

pub mod annex_b;
pub mod audio_receiver;
pub mod cranos_nvenc;
pub mod identity_file;
pub mod nvenc_client;
pub mod runtime_link;
pub mod slot_receiver;
pub mod stream_server;

pub use annex_b::{CodecKind, ParameterSets, SplitResult};
pub use audio_receiver::{
    AudioReceiver, AUDIO_BYTES_PER_FRAME, AUDIO_CHANNELS, AUDIO_FRAMES_PER_DATAGRAM,
    AUDIO_SAMPLE_RATE,
};
pub use cranos_nvenc::{
    resolve_virtgpu_res_handle, CranosNvencClient, CranosNvencHello, CranosTransport, RawDeviceIo,
    STATUS_STALE_SLOT,
};
pub use identity_file::load_or_create_identity;
pub use nvenc_client::{
    EncodeOutput, NvencClient, NvencCodec, NvencError, NvencFormat, NvencInit, NvencSession,
    NvencSlot,
};
pub use runtime_link::{GameEvent, GameFrame, GameHaptic, RuntimeError, RuntimeLink};
pub use slot_receiver::{
    send_slot_clear, send_slot_fd, send_slot_resource, send_slot_unregister, SlotReceiver,
    MAX_SLOTS,
};
pub use stream_server::{
    accept_one_draining_runtime, run_session_loop, AudioSlot, HostConfig, SessionOutcome,
    SessionStats, StreamError, StreamServer,
};
