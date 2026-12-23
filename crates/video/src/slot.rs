//! Latest-frame slot: producers overwrite, consumers share the newest frame.
//!
//! The slot keeps the newest published frame as a single `Arc<Frame>` plus a
//! `pending` flag:
//! - [`LatestFrameSlot::latest`] / [`LatestFrameSlot::take`] expose the pending
//!   frame until it is taken (cleared on take, overwritten by the next publish);
//! - [`LatestFrameSlot::latest_arc`] / [`LatestFrameSlot::newer_arc`] share the
//!   same retained `Arc` even after `take`, so several readers (GUI render,
//!   screenshot and MCP capture) can read it without stealing it from each
//!   other. `take` returns that shared `Arc` without copying pixels.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::format::Frame;

/// Counters for frame pipeline diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SlotStats {
    pub published: u64,
    /// Frames overwritten before the consumer took them.
    pub dropped: u64,
    pub taken: u64,
}

/// Single-slot frame buffer that drops old frames when the consumer is slow.
#[derive(Debug, Default)]
pub struct LatestFrameSlot {
    retained: Option<Arc<Frame>>,
    pending: bool,
    published_at: Option<Instant>,
    stats: SlotStats,
}

impl LatestFrameSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a frame, overwriting any unconsumed previous frame.
    ///
    /// Accepts an owned `Frame` or an existing `Arc<Frame>` so a shared frame
    /// can be re-published without copying its pixels.
    pub fn publish(&mut self, frame: impl Into<Arc<Frame>>) {
        if self.pending {
            self.stats.dropped += 1;
        }
        self.stats.published += 1;
        self.published_at = Some(Instant::now());
        self.retained = Some(frame.into());
        self.pending = true;
    }

    /// Borrow the latest unconsumed frame without consuming it.
    pub fn latest(&self) -> Option<&Frame> {
        if self.pending {
            self.retained.as_deref()
        } else {
            None
        }
    }

    /// Share the newest published frame (kept after [`take`](Self::take)).
    pub fn latest_arc(&self) -> Option<Arc<Frame>> {
        self.retained.clone()
    }

    /// Share the newest published frame together with its age.
    pub fn latest_arc_with_age(&self) -> Option<(Arc<Frame>, Duration)> {
        let frame = self.retained.clone()?;
        let age = self.published_at.map(|at| at.elapsed()).unwrap_or_default();
        Some((frame, age))
    }

    /// Sequence number of the newest published frame.
    pub fn sequence(&self) -> Option<u64> {
        self.retained.as_ref().map(|frame| frame.sequence)
    }

    /// Share the newest frame only when it is newer than `after_sequence`.
    ///
    /// `None` accepts any published frame (used before the first frame is
    /// observed). Returns the frame and its age.
    pub fn newer_arc(&self, after_sequence: Option<u64>) -> Option<(Arc<Frame>, Duration)> {
        let frame = self.retained.as_ref()?;
        if let Some(after) = after_sequence {
            if frame.sequence <= after {
                return None;
            }
        }
        let age = self.published_at.map(|at| at.elapsed()).unwrap_or_default();
        Some((Arc::clone(frame), age))
    }

    /// Take the pending frame, leaving the pending slot empty.
    ///
    /// The returned `Arc` shares pixels with the retained frame (zero-copy);
    /// the retained copy stays available to other readers. Returns `None` once
    /// the pending frame has already been taken.
    pub fn take(&mut self) -> Option<Arc<Frame>> {
        if !self.pending {
            return None;
        }
        self.pending = false;
        self.stats.taken += 1;
        self.retained.clone()
    }

    pub fn stats(&self) -> SlotStats {
        self.stats
    }

    /// Whether an unconsumed frame is pending for [`take`](Self::take).
    pub fn is_empty(&self) -> bool {
        !self.pending
    }

    /// Clear pending and retained frames without counting them as taken.
    pub fn clear(&mut self) {
        self.retained = None;
        self.pending = false;
        self.published_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::FrameFormat;

    fn frame(sequence: u64) -> Frame {
        Frame::new(sequence, 2, 2, FrameFormat::Rgba8, vec![sequence as u8; 16])
    }

    #[test]
    fn overwrites_unconsumed_frames_and_tracks_drops() {
        let mut slot = LatestFrameSlot::new();
        assert!(slot.take().is_none());

        slot.publish(frame(0));
        assert_eq!(slot.latest().unwrap().sequence, 0);
        assert_eq!(slot.stats().dropped, 0);

        slot.publish(frame(1));
        slot.publish(frame(2));
        assert_eq!(slot.latest().unwrap().sequence, 2);
        assert_eq!(
            slot.stats(),
            SlotStats {
                published: 3,
                dropped: 2,
                taken: 0
            }
        );

        let taken = slot.take().expect("latest frame");
        assert_eq!(taken.sequence, 2);
        assert!(slot.is_empty());
        assert_eq!(slot.stats().taken, 1);

        // Publishing after take does not count as a drop.
        slot.publish(frame(3));
        assert_eq!(slot.stats().dropped, 2);
        assert_eq!(slot.stats().published, 4);
    }

    #[test]
    fn clear_does_not_count_as_taken() {
        let mut slot = LatestFrameSlot::new();
        slot.publish(frame(7));
        slot.clear();
        assert!(slot.latest().is_none());
        assert!(slot.latest_arc().is_none());
        assert_eq!(slot.sequence(), None);
        assert_eq!(slot.stats().taken, 0);
        assert_eq!(slot.stats().published, 1);
    }

    #[test]
    fn retained_frame_survives_take_and_is_shared() {
        let mut slot = LatestFrameSlot::new();
        slot.publish(frame(4));
        let shared = slot.latest_arc().expect("retained frame");
        assert_eq!(shared.sequence, 4);

        let taken = slot.take().expect("pending frame");
        assert!(
            Arc::ptr_eq(&taken, &shared),
            "take shares the retained frame without copying pixels"
        );

        // The retained frame is still available after the pending slot emptied.
        assert!(slot.is_empty());
        assert!(slot.take().is_none());
        let still = slot.latest_arc().expect("retained after take");
        assert!(Arc::ptr_eq(&shared, &still));
        assert!(Arc::strong_count(&shared) >= 2);
        assert_eq!(slot.sequence(), Some(4));
        assert_eq!(slot.stats().taken, 1);
    }

    #[test]
    fn newer_arc_only_returns_frames_after_the_requested_sequence() {
        let mut slot = LatestFrameSlot::new();
        assert!(slot.newer_arc(None).is_none());
        slot.publish(frame(5));
        assert_eq!(slot.newer_arc(None).unwrap().0.sequence, 5);
        assert!(slot.newer_arc(Some(4)).is_some());
        assert!(slot.newer_arc(Some(5)).is_none());
        assert!(slot.newer_arc(Some(6)).is_none());
        slot.publish(frame(6));
        let (newer, age) = slot.newer_arc(Some(5)).expect("newer frame");
        assert_eq!(newer.sequence, 6);
        assert!(age <= Duration::from_secs(5));
    }
}
