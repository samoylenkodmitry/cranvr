//! Linux and CranOS VR streaming host backed by the isolated NVENC worker and `cranvr-proto`.

pub mod annex_b;
pub mod nvenc_client;
pub mod runtime_link;
pub mod stream_server;

pub use annex_b::{CodecKind, ParameterSets, SplitResult};
pub use nvenc_client::{
    EncodeOutput, NvencClient, NvencCodec, NvencError, NvencFormat, NvencInit, NvencSlot,
};
pub use runtime_link::{GameEvent, GameFrame, GameHaptic, RuntimeError, RuntimeLink};
pub use stream_server::{HostConfig, SessionStats, StreamError, StreamServer};
