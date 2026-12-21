//! Clipboard "Host Paste": type text to the target through the keyboard HID.
//!
//! Mirrors the macOS app's Host Paste behavior: clipboard text is mapped to
//! US-layout key presses with a short hold/gap timing, newlines/tabs become
//! Enter/Tab, and unsupported characters are skipped and counted. The queue
//! is driven by [`PasteJob::poll`] from the UI loop so long text never blocks
//! rendering or video.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use openterface_core::input::{build_keyboard, hid_code_from_char, modifiers, PKT_KEYBOARD_SIZE};

/// How long a key stays pressed before its release report is sent.
pub const PASTE_KEY_HOLD: Duration = Duration::from_millis(30);
/// Pause between releasing a key and pressing the next one.
pub const PASTE_KEY_GAP: Duration = Duration::from_millis(30);

const HID_ENTER: u8 = 0x28;
const HID_TAB: u8 = 0x2B;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PasteKey {
    usage: u8,
    modifiers: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PastePhase {
    Press,
    Release,
}

/// Progress snapshot exposed to the preview UI/log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PasteProgress {
    /// Number of supported characters queued (excluding skipped ones).
    pub total_chars: usize,
    /// Number of supported characters completely sent.
    pub typed_chars: usize,
    /// Unsupported characters skipped (non-ASCII/control).
    pub skipped_chars: usize,
    /// True after the final release report has been emitted.
    pub finished: bool,
}

impl PasteProgress {
    pub fn ratio(&self) -> f32 {
        if self.total_chars == 0 {
            1.0
        } else {
            (self.typed_chars as f32 / self.total_chars as f32).clamp(0.0, 1.0)
        }
    }
}

/// One queued paste job with deterministic timing.
#[derive(Debug)]
pub struct PasteJob {
    keys: VecDeque<PasteKey>,
    total_chars: usize,
    typed_chars: usize,
    skipped_chars: usize,
    flags: u8,
    phase: PastePhase,
    ready_at: Instant,
    finished: bool,
}

impl PasteJob {
    /// Build a paste job for `text`. ASCII printable characters use the
    /// US-layout mapping; `\n`, `\r\n` and `\r` map to Enter, `\t` to Tab;
    /// other characters are skipped.
    pub fn new(text: &str, flags: u8, now: Instant) -> Self {
        let mut keys = VecDeque::new();
        let mut skipped_chars = 0usize;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    keys.push_back(PasteKey {
                        usage: HID_ENTER,
                        modifiers: 0,
                    });
                }
                '\n' => keys.push_back(PasteKey {
                    usage: HID_ENTER,
                    modifiers: 0,
                }),
                '\t' => keys.push_back(PasteKey {
                    usage: HID_TAB,
                    modifiers: 0,
                }),
                _ => match hid_code_from_char(ch) {
                    Some((usage, needs_shift)) => keys.push_back(PasteKey {
                        usage,
                        modifiers: if needs_shift { modifiers::LSHIFT } else { 0 },
                    }),
                    None => skipped_chars += 1,
                },
            }
        }
        let total_chars = keys.len();
        let finished = total_chars == 0;
        Self {
            keys,
            total_chars,
            typed_chars: 0,
            skipped_chars,
            flags,
            phase: PastePhase::Press,
            ready_at: now,
            finished,
        }
    }

    pub fn progress(&self) -> PasteProgress {
        PasteProgress {
            total_chars: self.total_chars,
            typed_chars: self.typed_chars,
            skipped_chars: self.skipped_chars,
            finished: self.finished,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Emit the next keyboard report if `now` has reached its scheduled time.
    pub fn poll(&mut self, now: Instant) -> Option<[u8; PKT_KEYBOARD_SIZE]> {
        if self.finished || now < self.ready_at {
            return None;
        }
        match self.phase {
            PastePhase::Press => {
                let key = *self.keys.front()?;
                let packet = build_keyboard(key.modifiers, &[key.usage], self.flags).ok()?;
                self.phase = PastePhase::Release;
                self.ready_at = now + PASTE_KEY_HOLD;
                Some(packet)
            }
            PastePhase::Release => {
                let packet = build_keyboard(0, &[], self.flags).ok()?;
                self.keys.pop_front();
                self.typed_chars += 1;
                self.phase = PastePhase::Press;
                self.ready_at = now + PASTE_KEY_GAP;
                if self.keys.is_empty() {
                    self.finished = true;
                }
                Some(packet)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openterface_core::input::{checksum, keyboard_flags};

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    #[test]
    fn maps_ascii_shift_newline_tab_crlf_and_skips_unicode() {
        let t0 = Instant::now();
        let job = PasteJob::new("aA\r\n\t中", keyboard_flags::NONE, t0);
        let progress = job.progress();
        assert_eq!(progress.total_chars, 4);
        assert_eq!(progress.skipped_chars, 1);
        assert!(!progress.finished);
    }

    #[test]
    fn empty_or_unsupported_only_text_finishes_without_packets() {
        let t0 = Instant::now();
        let mut empty = PasteJob::new("", keyboard_flags::NONE, t0);
        assert!(empty.is_finished());
        assert_eq!(empty.progress().total_chars, 0);
        assert_eq!(empty.poll(t0), None);

        let unsupported = PasteJob::new("中文", keyboard_flags::NONE, t0);
        let progress = unsupported.progress();
        assert_eq!(progress.total_chars, 0);
        assert_eq!(progress.skipped_chars, 2);
        assert!(progress.finished);
    }

    #[test]
    fn press_hold_release_gap_schedule_emits_ordered_packets() {
        let t0 = Instant::now();
        let mut job = PasteJob::new("aA", keyboard_flags::NONE, t0);
        assert_eq!(job.progress().ratio(), 0.0);

        // Press 'a' immediately.
        let press_a = job.poll(t0).expect("press a");
        assert_eq!(&press_a[7..13], &[0x04, 0, 0, 0, 0, 0]);
        assert_eq!(press_a[13], checksum(&press_a[..13]));
        assert_eq!(job.progress().typed_chars, 0);

        // Nothing is emitted before the hold timeout.
        assert_eq!(
            job.poll(at(t0, PASTE_KEY_HOLD.as_millis() as u64 - 1)),
            None
        );

        // Release 'a'.
        let release_a = job
            .poll(at(t0, PASTE_KEY_HOLD.as_millis() as u64))
            .expect("release a");
        assert_eq!(&release_a[5..13], &[0u8; 8]);
        assert_eq!(job.progress().typed_chars, 1);

        // Gap before pressing the next key.
        let release_time = PASTE_KEY_HOLD.as_millis() as u64;
        assert_eq!(job.poll(at(t0, release_time + 1)), None);

        // Press 'A' with left shift after hold+gap.
        let press_a_shift = job
            .poll(at(t0, release_time + PASTE_KEY_GAP.as_millis() as u64))
            .expect("press A");
        assert_eq!(press_a_shift[5], modifiers::LSHIFT);
        assert_eq!(&press_a_shift[7..13], &[0x04, 0, 0, 0, 0, 0]);

        let release_a_shift = job
            .poll(at(
                t0,
                release_time + PASTE_KEY_GAP.as_millis() as u64 + PASTE_KEY_HOLD.as_millis() as u64,
            ))
            .expect("release A");
        assert_eq!(&release_a_shift[5..13], &[0u8; 8]);
        assert!(job.is_finished());
        assert_eq!(job.progress().typed_chars, 2);
        assert_eq!(job.progress().ratio(), 1.0);
        assert_eq!(job.poll(at(t0, 10_000)), None);
    }

    #[test]
    fn newline_and_tab_use_enter_and_tab_usages() {
        let t0 = Instant::now();
        let mut job = PasteJob::new("\n\t", keyboard_flags::NONE, t0);
        let enter = job.poll(t0).expect("enter press");
        assert_eq!(&enter[7..13], &[HID_ENTER, 0, 0, 0, 0, 0]);
        let t1 = at(t0, PASTE_KEY_HOLD.as_millis() as u64);
        assert!(job.poll(t1).is_some()); // release enter
        let t2 = at(t1, PASTE_KEY_GAP.as_millis() as u64);
        let tab = job.poll(t2).expect("tab press");
        assert_eq!(&tab[7..13], &[HID_TAB, 0, 0, 0, 0, 0]);
    }
}
