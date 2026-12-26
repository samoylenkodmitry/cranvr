//! Enforces strict video reference continuity over lossy UDP and Wi-Fi links.
//!
//! - In-order frames pass through at once with zero delay.
//! - Minor 1-to-2 frame packet reorderings are buffered and released in order without an IDR.
//! - After any lost frame, orphaned P-frames are suppressed until a clean IDR or LTR refresh
//!   arrives so hardware decoders never render smeared reference corruption.

use std::collections::BTreeMap;

/// Maximum forward frame gap buffered for minor out-of-order Wi-Fi arrivals before requesting
/// recovery.
const MAX_REORDER_GAP: i32 = 2;

/// Gates decoded video units by monotonic wrapping `u32` sequence number.
pub struct VideoSequenceGate<T> {
    expected_seq: Option<u32>,
    awaiting_recovery: bool,
    held: BTreeMap<u32, T>,
}

impl<T> Default for VideoSequenceGate<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> VideoSequenceGate<T> {
    pub fn new() -> Self {
        Self {
            expected_seq: None,
            awaiting_recovery: false,
            held: BTreeMap::new(),
        }
    }

    /// Resets continuity back to the initial pre-keyframe state.
    pub fn reset(&mut self) {
        self.expected_seq = None;
        self.awaiting_recovery = false;
        self.held.clear();
    }

    /// True while non-recovery P-frames are being suppressed until an IDR or LTR refresh arrives.
    pub fn is_awaiting_recovery(&self) -> bool {
        self.awaiting_recovery
    }

    /// Marks an incomplete frame as lost and suppresses orphaned P-frames until recovery arrives.
    pub fn on_lost_incomplete(&mut self) {
        self.held.clear();
        self.awaiting_recovery = true;
    }

    /// Processes a completed video frame and pushes ready in-order frames into `out`.
    /// Returns `true` when a sequence gap exceeds the reorder window and requires recovery.
    pub fn on_complete(&mut self, seq: u32, is_recovery: bool, item: T, out: &mut Vec<T>) -> bool {
        if is_recovery {
            self.awaiting_recovery = false;
            self.held.clear();
            self.expected_seq = Some(seq.wrapping_add(1));
            out.push(item);
            return false;
        }
        if self.awaiting_recovery {
            return false;
        }
        let Some(exp) = self.expected_seq else {
            return false;
        };
        if seq == exp {
            out.push(item);
            let mut next = seq.wrapping_add(1);
            while let Some(queued) = self.held.remove(&next) {
                out.push(queued);
                next = next.wrapping_add(1);
            }
            self.expected_seq = Some(next);
            return false;
        }
        let delta = seq.wrapping_sub(exp) as i32;
        if delta < 0 {
            return false;
        }
        if delta <= MAX_REORDER_GAP && self.held.len() < MAX_REORDER_GAP as usize {
            self.held.insert(seq, item);
            return false;
        }
        self.held.clear();
        self.awaiting_recovery = true;
        true
    }
}
