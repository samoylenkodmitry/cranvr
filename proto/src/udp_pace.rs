//! UDP burst pacing and kernel TX-ring backpressure (`ENOBUFS` / `WouldBlock`).
//!
//! Large multi-hundred-packet IDRs over Wi-Fi can exhaust macOS and Linux interface send rings
//! (`ENOBUFS`: 55 on macOS/BSD, 105 on Linux/Android) or mobile kernel receive buffers. Retrying
//! briefly on `ENOBUFS` and pacing large bursts every 8 packets avoids sender-side packet drops
//! while adding zero delay to loopback traffic and normal small P-frames.

use std::{
    io,
    net::IpAddr,
    thread,
    time::{Duration, Instant},
};

/// Maximum retries on local kernel TX-ring congestion before giving up on one datagram.
const MAX_BACKPRESSURE_RETRIES: u32 = 32;
/// Packets per pacing group for large non-loopback bursts.
const PACE_GROUP: usize = 8;

/// Returns `true` when `err` indicates local kernel UDP TX-ring saturation (`WouldBlock` or
/// `ENOBUFS`: 55 on macOS/BSD, 105 on Linux/Android).
pub fn is_tx_queue_full(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::WouldBlock || matches!(err.raw_os_error(), Some(55) | Some(105))
}

/// Spins for a short sub-millisecond interval without hitting OS timer coalescing oversleep.
pub fn spin_pause(dur: Duration) {
    let end = Instant::now() + dur;
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

/// Invokes a UDP send closure, backing off briefly when the local kernel TX ring is full instead
/// of immediately dropping a fragment. Returns `(result, hit_backpressure)`.
pub fn send_with_backpressure<T>(mut send: impl FnMut() -> io::Result<T>) -> (io::Result<T>, bool) {
    let mut congested = false;
    for attempt in 0..MAX_BACKPRESSURE_RETRIES {
        match send() {
            Ok(v) => return (Ok(v), congested),
            Err(e) if is_tx_queue_full(&e) && attempt + 1 < MAX_BACKPRESSURE_RETRIES => {
                congested = true;
                if attempt < 4 {
                    spin_pause(Duration::from_micros(200));
                } else {
                    thread::sleep(Duration::from_micros(400));
                }
            }
            Err(e) => return (Err(e), congested),
        }
    }
    (
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "udp tx queue full after retries",
        )),
        congested,
    )
}

/// Per-burst adaptive UDP pacer for multi-packet video or tile frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpBurstPacer {
    pace_us: u64,
}

impl UdpBurstPacer {
    /// Creates a pacer sized for `packet_count` packets sent to `peer_ip`.
    /// Loopback links and bursts up to 24 packets receive zero pacing.
    pub fn for_burst(peer_ip: IpAddr, packet_count: usize) -> Self {
        Self::for_burst_over(peer_ip, packet_count, 24)
    }

    /// Creates a pacer tailored for high-bandwidth local LAN / Thunderbolt bursts: zero delay
    /// up to 96 packets (~130 KB) and light pacing on huge keyframes, still escalating smoothly
    /// via [`Self::on_congestion`] if the local kernel TX ring ever reports `ENOBUFS`.
    pub fn for_lan_burst(peer_ip: IpAddr, packet_count: usize) -> Self {
        let pace_us = if peer_ip.is_loopback() || packet_count <= 96 {
            0
        } else if packet_count > 320 {
            90
        } else {
            40
        };
        Self { pace_us }
    }

    /// Creates a pacer that stays at zero delay for loopback links and bursts up to `min_packets`,
    /// while smoothly pacing larger bursts (and still escalating on `ENOBUFS` via
    /// [`Self::on_congestion`]).
    pub fn for_burst_over(peer_ip: IpAddr, packet_count: usize, min_packets: usize) -> Self {
        let pace_us = if peer_ip.is_loopback() || packet_count <= min_packets {
            0
        } else if packet_count > 160 {
            240
        } else if packet_count > 72 {
            140
        } else {
            75
        };
        Self { pace_us }
    }

    /// Current microsecond pause applied after each group of 8 packets.
    pub fn pace_us(&self) -> u64 {
        self.pace_us
    }

    /// Escalates pacing after a local `ENOBUFS` event so remaining packets glide under the NIC
    /// drain rate instead of repeatedly stalling on the kernel queue.
    pub fn on_congestion(&mut self) {
        self.pace_us = (self.pace_us.max(150) * 2).min(900);
    }

    /// Pauses briefly after packet `idx` (0-based) of `total_packets` when pacing is active.
    pub fn after_packet(&self, idx: usize, total_packets: usize) {
        if self.pace_us > 0 && idx % PACE_GROUP == PACE_GROUP - 1 && idx + 1 < total_packets {
            spin_pause(Duration::from_micros(self.pace_us));
        }
    }
}
