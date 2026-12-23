//! Clipboard "Host Paste": type text to the target through the keyboard HID.
//!
//! Mirrors the macOS app's Host Paste behavior: clipboard text is mapped to
//! target-layout key presses with a short hold/gap timing, newlines/tabs become
//! Enter/Tab, and unsupported characters are skipped and counted. A character
//! may need several steps (dead-key sequences such as `â` on AZERTY or
//! capitalized accented letters on QWERTZ/QWERTY-ES); each step is sent as its
//! own press hold/release/gap cycle before the next step is pressed. The queue
//! is driven by [`PasteJob::poll`] from the UI loop so long text never blocks
//! rendering or video.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use openterface_kvm_essential_core::input::{build_keyboard, modifiers, PKT_KEYBOARD_SIZE};

use crate::layout::{builtin_default_layout, KeyboardLayout, ResolvedStep, ResolvedSteps};

/// How long a key stays pressed before its release report is sent.
pub const PASTE_KEY_HOLD: Duration = Duration::from_millis(30);
/// Pause between releasing a key and pressing the next one (or next step).
pub const PASTE_KEY_GAP: Duration = Duration::from_millis(30);

const HID_ENTER: u8 = 0x28;
const HID_TAB: u8 = 0x2B;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PasteItem {
    steps: ResolvedSteps,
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
    /// Total number of key-down steps queued (dead-key sequences use >1).
    pub total_steps: usize,
    /// Number of key-down steps whose release report has been sent.
    pub steps_sent: usize,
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
    items: VecDeque<PasteItem>,
    total_chars: usize,
    typed_chars: usize,
    skipped_chars: usize,
    total_steps: usize,
    steps_sent: usize,
    flags: u8,
    phase: PastePhase,
    step_index: usize,
    ready_at: Instant,
    finished: bool,
}

impl PasteJob {
    /// Build a paste job for `text` using the built-in US layout.
    ///
    /// Compatibility wrapper around [`PasteJob::with_layout`] that preserves
    /// the historical ASCII/US mapping.
    pub fn new(text: &str, flags: u8, now: Instant) -> Self {
        Self::with_layout(text, builtin_default_layout(), flags, now)
    }

    /// Build a paste job for `text` on the target `layout`.
    ///
    /// `\n`, `\r\n` and `\r` map to Enter, `\t` to Tab; other characters are
    /// resolved through `layout` (Shift/AltGr symbols, accented keys,
    /// `unicode_map` fallback and multi-step dead-key sequences). Characters
    /// the layout cannot produce are skipped and counted.
    pub fn with_layout(text: &str, layout: &KeyboardLayout, flags: u8, now: Instant) -> Self {
        let mut items = VecDeque::new();
        let mut skipped_chars = 0usize;
        let mut total_steps = 0usize;
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            let steps = match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    Some(ResolvedSteps::single(ResolvedStep {
                        usage: HID_ENTER,
                        modifiers: modifiers::NONE,
                    }))
                }
                '\n' => Some(ResolvedSteps::single(ResolvedStep {
                    usage: HID_ENTER,
                    modifiers: modifiers::NONE,
                })),
                '\t' => Some(ResolvedSteps::single(ResolvedStep {
                    usage: HID_TAB,
                    modifiers: modifiers::NONE,
                })),
                _ => layout.steps_for_char(ch),
            };
            match steps {
                Some(steps) if !steps.is_empty() => {
                    total_steps += steps.len();
                    items.push_back(PasteItem { steps });
                }
                _ => skipped_chars += 1,
            }
        }
        let total_chars = items.len();
        let finished = total_chars == 0;
        Self {
            items,
            total_chars,
            typed_chars: 0,
            skipped_chars,
            total_steps,
            steps_sent: 0,
            flags,
            phase: PastePhase::Press,
            step_index: 0,
            ready_at: now,
            finished,
        }
    }

    pub fn progress(&self) -> PasteProgress {
        PasteProgress {
            total_chars: self.total_chars,
            typed_chars: self.typed_chars,
            skipped_chars: self.skipped_chars,
            total_steps: self.total_steps,
            steps_sent: self.steps_sent,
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
                let item = self.items.front()?;
                let step = *item.steps.get(self.step_index)?;
                let packet = build_keyboard(step.modifiers, &[step.usage], self.flags).ok()?;
                self.phase = PastePhase::Release;
                self.ready_at = now + PASTE_KEY_HOLD;
                Some(packet)
            }
            PastePhase::Release => {
                let packet = build_keyboard(0, &[], self.flags).ok()?;
                self.steps_sent += 1;
                self.step_index += 1;
                let item_done = self
                    .items
                    .front()
                    .is_some_and(|item| self.step_index >= item.steps.len());
                if item_done {
                    self.items.pop_front();
                    self.typed_chars += 1;
                    self.step_index = 0;
                }
                self.phase = PastePhase::Press;
                self.ready_at = now + PASTE_KEY_GAP;
                if self.items.is_empty() {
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
    use crate::layout::LayoutCatalog;
    use openterface_kvm_essential_core::input::{checksum, keyboard_flags};

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    fn layout(id: &str) -> KeyboardLayout {
        LayoutCatalog::builtin()
            .get(id)
            .unwrap_or_else(|| panic!("missing built-in layout {id}"))
            .clone()
    }

    /// Drain a job at the deterministic hold/gap cadence, returning every
    /// emitted keyboard report with the virtual time it was emitted at.
    fn drain(job: &mut PasteJob, now: Instant) -> Vec<(Instant, [u8; PKT_KEYBOARD_SIZE])> {
        let mut packets = Vec::new();
        let mut now = now;
        let mut guard = 0;
        while !job.is_finished() && guard < 10_000 {
            guard += 1;
            if let Some(packet) = job.poll(now) {
                packets.push((now, packet));
            } else {
                now = job.ready_at;
            }
        }
        packets
    }

    fn press_packets(packets: &[(Instant, [u8; PKT_KEYBOARD_SIZE])]) -> Vec<[u8; 14]> {
        packets
            .iter()
            .enumerate()
            .filter(|(index, _)| index % 2 == 0)
            .map(|(_, (_, packet))| *packet)
            .collect()
    }

    fn assert_full_release(packet: &[u8; PKT_KEYBOARD_SIZE]) {
        assert_eq!(&packet[5..13], &[0u8; 8]);
        assert_eq!(packet[13], checksum(&packet[..13]));
    }

    fn assert_press(packet: &[u8; PKT_KEYBOARD_SIZE], modifiers: u8, usage: u8) {
        assert_eq!(packet[5], modifiers, "modifiers byte");
        assert_eq!(&packet[7..13], &[usage, 0, 0, 0, 0, 0], "key slots");
        assert_eq!(packet[13], checksum(&packet[..13]));
    }

    #[test]
    fn maps_ascii_shift_newline_tab_crlf_and_skips_unicode() {
        let t0 = Instant::now();
        let job = PasteJob::new("aA\r\n\t中", keyboard_flags::NONE, t0);
        let progress = job.progress();
        assert_eq!(progress.total_chars, 4);
        assert_eq!(progress.skipped_chars, 1);
        assert_eq!(progress.total_steps, 4);
        assert!(!progress.finished);
    }

    #[test]
    fn empty_or_unsupported_only_text_finishes_without_packets() {
        let t0 = Instant::now();
        let mut empty = PasteJob::new("", keyboard_flags::NONE, t0);
        assert!(empty.is_finished());
        assert_eq!(empty.progress().total_chars, 0);
        assert_eq!(empty.progress().total_steps, 0);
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
        assert_eq!(job.progress().steps_sent, 0);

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
        assert_eq!(job.progress().steps_sent, 1);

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
        assert_eq!(job.progress().steps_sent, 2);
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

    #[test]
    fn german_layout_paste_emits_umlauts_sharp_s_euro_and_altgr_at() {
        let de = layout("qwertz_de");
        let t0 = Instant::now();
        let mut job = PasteJob::with_layout("äöüß€@", &de, keyboard_flags::NONE, t0);
        let progress = job.progress();
        assert_eq!(progress.total_chars, 6);
        assert_eq!(progress.skipped_chars, 0);
        assert_eq!(progress.total_steps, 6);

        let packets = drain(&mut job, t0);
        assert_eq!(packets.len(), 12);
        let presses = press_packets(&packets);
        assert_press(&presses[0], 0, de.key_usage("Key_Adiaeresis").unwrap());
        assert_press(&presses[1], 0, de.key_usage("Key_Odiaeresis").unwrap());
        assert_press(&presses[2], 0, de.key_usage("Key_Udiaeresis").unwrap());
        assert_press(&presses[3], 0, de.key_usage("Key_ssharp").unwrap());
        assert_press(&presses[4], modifiers::RALT, 0x08); // € via U+20AC
        assert_press(&presses[5], modifiers::RALT, de.key_usage("Key_Q").unwrap()); // @

        // Every release report is a full release with no modifiers/keys.
        for (index, (_, packet)) in packets.iter().enumerate() {
            if index % 2 == 1 {
                assert_full_release(packet);
            }
        }
        // Exact hold/gap cadence between consecutive reports.
        let hold = PASTE_KEY_HOLD.as_millis() as u64;
        let gap = PASTE_KEY_GAP.as_millis() as u64;
        for pair in packets.windows(2) {
            let delta = pair[1].0.duration_since(pair[0].0).as_millis() as u64;
            assert!(delta == hold || delta == gap, "unexpected delta {delta}ms");
        }
        assert_eq!(job.progress().typed_chars, 6);
        assert_eq!(job.progress().steps_sent, 6);
        assert_eq!(job.progress().ratio(), 1.0);
    }

    #[test]
    fn german_uppercase_umlaut_and_shifted_symbols_include_lshift() {
        let de = layout("qwertz_de");
        let t0 = Instant::now();
        let mut job = PasteJob::with_layout("Ä°!", &de, keyboard_flags::NONE, t0);
        let packets = drain(&mut job, t0);
        let presses = press_packets(&packets);
        assert_press(
            &presses[0],
            modifiers::LSHIFT,
            de.key_usage("Key_Adiaeresis").unwrap(),
        );
        // ° is Shift+^ on a German target.
        assert_press(
            &presses[1],
            modifiers::LSHIFT,
            de.key_usage("Key_AsciiCircum").unwrap(),
        );
        // '!' is Shift+1.
        assert_press(
            &presses[2],
            modifiers::LSHIFT,
            de.key_usage("Key_1").unwrap(),
        );
        assert_eq!(job.progress().typed_chars, 3);
    }

    #[test]
    fn french_layout_paste_handles_unicode_fallback_altgr_and_dead_keys() {
        let fr = layout("azerty_fr");
        let t0 = Instant::now();
        // é è ç à are dedicated keys; € is AltGr+E via unicode_map;
        // â is a two-step dead-key sequence (^ then a).
        let mut job = PasteJob::with_layout("éèçà€â", &fr, keyboard_flags::NONE, t0);
        let progress = job.progress();
        assert_eq!(progress.total_chars, 6);
        assert_eq!(progress.skipped_chars, 0);
        assert_eq!(progress.total_steps, 7);

        let packets = drain(&mut job, t0);
        // 5 single-step chars + 1 two-step char = 7 press/release cycles.
        assert_eq!(packets.len(), 14);
        let presses = press_packets(&packets);
        assert_press(&presses[0], 0, fr.key_usage("Key_Eacute").unwrap());
        assert_press(&presses[1], 0, fr.key_usage("Key_Egrave").unwrap());
        assert_press(&presses[2], 0, fr.key_usage("Key_Ccedilla").unwrap());
        assert_press(&presses[3], 0, fr.key_usage("Key_Agrave").unwrap());
        assert_press(&presses[4], modifiers::RALT, 0x08);
        assert_press(&presses[5], 0, fr.key_usage("Key_Dead_Circumflex").unwrap());
        assert_press(&presses[6], 0, fr.key_usage("Key_A").unwrap());

        // typed_chars increments per character, not per step: after the 6th
        // press (dead key) the 5th character (€) is done, and the 6th ('â')
        // only completes after its second step's release.
        assert_eq!(job.progress().typed_chars, 6);
        assert_eq!(job.progress().steps_sent, 7);
        assert!(job.progress().finished);

        // Verify character-level progress across the dead-key sequence.
        let t0 = Instant::now();
        let mut stepwise = PasteJob::with_layout("€â", &fr, keyboard_flags::NONE, t0);
        assert!(stepwise.poll(t0).is_some()); // press €
        let t = at(t0, PASTE_KEY_HOLD.as_millis() as u64);
        assert!(stepwise.poll(t).is_some()); // release €
        assert_eq!(stepwise.progress().typed_chars, 1);
        let t = at(t, PASTE_KEY_GAP.as_millis() as u64);
        let dead = stepwise.poll(t).expect("press dead circumflex");
        assert_eq!(dead[5], 0);
        assert_eq!(
            &dead[7..13],
            &[fr.key_usage("Key_Dead_Circumflex").unwrap(), 0, 0, 0, 0, 0]
        );
        let t = at(t, PASTE_KEY_HOLD.as_millis() as u64);
        assert!(stepwise.poll(t).is_some()); // release dead key
        assert_eq!(stepwise.progress().typed_chars, 1); // 'â' not done yet
        assert_eq!(stepwise.progress().steps_sent, 2);
        let t = at(t, PASTE_KEY_GAP.as_millis() as u64);
        let a = stepwise.poll(t).expect("press base letter");
        assert_eq!(&a[7..13], &[fr.key_usage("Key_A").unwrap(), 0, 0, 0, 0, 0]);
        let t = at(t, PASTE_KEY_HOLD.as_millis() as u64);
        assert!(stepwise.poll(t).is_some()); // release base letter
        assert_eq!(stepwise.progress().typed_chars, 2);
        assert_eq!(stepwise.progress().steps_sent, 3);
        assert!(stepwise.is_finished());
    }

    #[test]
    fn spanish_dead_key_sequences_and_shifted_accented_letters() {
        let es = layout("qwerty_es");
        let t0 = Instant::now();
        // ñ is a dedicated key; á/é are dead-key sequences; Á is
        // [Key_Dead_Acute, Shift+Key_A]; € is AltGr+E (XKB es/basic AD03).
        let mut job = PasteJob::with_layout("ñáéÁ€", &es, keyboard_flags::NONE, t0);
        let progress = job.progress();
        assert_eq!(progress.total_chars, 5);
        assert_eq!(progress.total_steps, 8);

        let packets = drain(&mut job, t0);
        let presses = press_packets(&packets);
        assert_eq!(presses.len(), 8);
        assert_press(&presses[0], 0, es.key_usage("Key_Ntilde").unwrap());
        assert_press(&presses[1], 0, es.key_usage("Key_Dead_Acute").unwrap());
        assert_press(&presses[2], 0, es.key_usage("Key_A").unwrap());
        assert_press(&presses[3], 0, es.key_usage("Key_Dead_Acute").unwrap());
        assert_press(&presses[4], 0, es.key_usage("Key_E").unwrap());
        assert_press(&presses[5], 0, es.key_usage("Key_Dead_Acute").unwrap());
        assert_press(
            &presses[6],
            modifiers::LSHIFT,
            es.key_usage("Key_A").unwrap(),
        );
        assert_press(&presses[7], modifiers::RALT, es.key_usage("Key_E").unwrap());
        assert_eq!(job.progress().typed_chars, 5);
        assert_eq!(job.progress().steps_sent, 8);
        assert!(job.progress().finished);
    }

    #[test]
    fn uk_and_japanese_layouts_shift_and_yen_paste_correctly() {
        let t0 = Instant::now();
        let uk = layout("qwerty_uk");
        let mut job = PasteJob::with_layout("@€£", &uk, keyboard_flags::NONE, t0);
        let presses = press_packets(&drain(&mut job, t0));
        assert_press(
            &presses[0],
            modifiers::LSHIFT,
            uk.key_usage("Key_Apostrophe").unwrap(),
        );
        assert_press(&presses[1], modifiers::RALT, uk.key_usage("Key_4").unwrap());
        assert_press(
            &presses[2],
            modifiers::LSHIFT,
            uk.key_usage("Key_3").unwrap(),
        );

        let jp = layout("japanese");
        let t0 = Instant::now();
        let mut job = PasteJob::with_layout("¥|", &jp, keyboard_flags::NONE, t0);
        let presses = press_packets(&drain(&mut job, t0));
        assert_press(&presses[0], 0, 0x89); // ¥ = Key_Yen
                                            // '|' is Shift+Key_Yen in the JIS table.
        assert_press(&presses[1], modifiers::LSHIFT, 0x89);
    }

    #[test]
    fn mixed_ascii_accented_and_cjk_counts_progress_per_character() {
        let fr = layout("azerty_fr");
        let t0 = Instant::now();
        // "A中é\n" -> A (Shift+a on AZERTY), CJK skipped, é, Enter.
        let mut job = PasteJob::with_layout("A中é\n", &fr, keyboard_flags::NONE, t0);
        let progress = job.progress();
        assert_eq!(progress.total_chars, 3);
        assert_eq!(progress.skipped_chars, 1);
        assert_eq!(progress.total_steps, 3);
        assert_eq!(progress.ratio(), 0.0);

        let packets = drain(&mut job, t0);
        let presses = press_packets(&packets);
        assert_press(
            &presses[0],
            modifiers::LSHIFT,
            fr.key_usage("Key_A").unwrap(),
        );
        assert_press(&presses[1], 0, fr.key_usage("Key_Eacute").unwrap());
        assert_press(&presses[2], 0, HID_ENTER);
        assert_eq!(job.progress().typed_chars, 3);
        assert_eq!(job.progress().steps_sent, 3);
        assert_eq!(job.progress().ratio(), 1.0);
        assert!(job.progress().finished);
    }

    #[test]
    fn crlf_still_collapses_to_one_enter_on_layout_paste() {
        let de = layout("qwertz_de");
        let t0 = Instant::now();
        let job = PasteJob::with_layout("a\r\nb\rc", &de, keyboard_flags::NONE, t0);
        let progress = job.progress();
        assert_eq!(progress.total_chars, 5);
        assert_eq!(progress.total_steps, 5);
    }

    #[test]
    fn workaround_flags_are_forwarded_to_paste_reports() {
        let de = layout("qwertz_de");
        let t0 = Instant::now();
        let mut job = PasteJob::with_layout("@!", &de, keyboard_flags::CH9329_WORKAROUND, t0);
        // '@' needs AltGr: the workaround keeps only Ctrl/Shift in the modifier
        // byte and expands RightAlt to HID 0xE6 ahead of Key_Q (0x14).
        let press = job.poll(t0).expect("press @");
        assert_eq!(press[5], 0);
        assert_eq!(&press[7..13], &[0xE6, 0x14, 0, 0, 0, 0]);
        assert_eq!(press[13], checksum(&press[..13]));
        let release = job
            .poll(at(t0, PASTE_KEY_HOLD.as_millis() as u64))
            .expect("release @");
        assert_eq!(&release[5..13], &[0u8; 8]);
        assert_eq!(release[13], checksum(&release[..13]));
        // '!' is Shift+1: LShift stays in the modifier byte and expands too.
        let t1 = at(
            at(t0, PASTE_KEY_HOLD.as_millis() as u64),
            PASTE_KEY_GAP.as_millis() as u64,
        );
        let press = job.poll(t1).expect("press !");
        assert_eq!(press[5], modifiers::LSHIFT);
        assert_eq!(&press[7..13], &[0xE1, 0x1E, 0, 0, 0, 0]);
        assert_eq!(press[13], checksum(&press[..13]));
    }
}
