//! Latest-frame slot: producers overwrite, UI always reads the newest frame.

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
    latest: Option<Frame>,
    stats: SlotStats,
}

impl LatestFrameSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a frame, overwriting any unconsumed previous frame.
    pub fn publish(&mut self, frame: Frame) {
        if self.latest.is_some() {
            self.stats.dropped += 1;
        }
        self.stats.published += 1;
        self.latest = Some(frame);
    }

    /// Borrow the latest frame without consuming it.
    pub fn latest(&self) -> Option<&Frame> {
        self.latest.as_ref()
    }

    /// Take the latest frame (consumer side), leaving the slot empty.
    pub fn take(&mut self) -> Option<Frame> {
        let frame = self.latest.take();
        if frame.is_some() {
            self.stats.taken += 1;
        }
        frame
    }

    pub fn stats(&self) -> SlotStats {
        self.stats
    }

    pub fn is_empty(&self) -> bool {
        self.latest.is_none()
    }

    /// Clear whatever is left without counting it as taken.
    pub fn clear(&mut self) {
        self.latest = None;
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
        assert_eq!(slot.stats().taken, 0);
        assert_eq!(slot.stats().published, 1);
    }
}
