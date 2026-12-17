//! Unified hot-plug polling primitives (plan Phase 6).
//!
//! The host app polls HID, serial, camera and audio device lists once per
//! second ([`SessionConfig::hotplug_poll_ms`]) and feeds the observed
//! [`DevicePresence`] into a [`HotplugTracker`]. A changed snapshot is only
//! committed once it stays stable for the OS-specific debounce window
//! (Linux USB re-enumeration needs at least 1.5 s, other hosts 300-500 ms),
//! and the committed [`PresenceDelta`] drives the session orchestrator.
//!
//! All timing is expressed with explicit `Instant` timestamps so the debounce
//! and poll cadence are host-independent and unit tested.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crate::session::SessionConfig;

/// Subsystems covered by the unified hot-plug poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Subsystem {
    Hid,
    Serial,
    Camera,
    Audio,
}

impl Subsystem {
    pub const ALL: [Subsystem; 4] = [
        Subsystem::Hid,
        Subsystem::Serial,
        Subsystem::Camera,
        Subsystem::Audio,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Subsystem::Hid => "hid",
            Subsystem::Serial => "serial",
            Subsystem::Camera => "camera",
            Subsystem::Audio => "audio",
        }
    }
}

/// Snapshot of the identifiers currently present in each subsystem.
///
/// Keys are opaque stable identifiers (HID locator, serial path, camera
/// unique id, audio device uid). Callers filter the raw enumeration to the
/// selected device before building the snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DevicePresence {
    pub hid: BTreeSet<String>,
    pub serial: BTreeSet<String>,
    pub camera: BTreeSet<String>,
    pub audio: BTreeSet<String>,
}

impl DevicePresence {
    pub fn set(&mut self, subsystem: Subsystem, key: impl Into<String>) {
        self.set_mut(subsystem).insert(key.into());
    }

    pub fn contains(&self, subsystem: Subsystem, key: &str) -> bool {
        self.set_ref(subsystem).contains(key)
    }

    /// True when at least one identifier of the subsystem is present.
    pub fn has(&self, subsystem: Subsystem) -> bool {
        !self.set_ref(subsystem).is_empty()
    }

    pub fn set_ref(&self, subsystem: Subsystem) -> &BTreeSet<String> {
        match subsystem {
            Subsystem::Hid => &self.hid,
            Subsystem::Serial => &self.serial,
            Subsystem::Camera => &self.camera,
            Subsystem::Audio => &self.audio,
        }
    }

    pub fn set_mut(&mut self, subsystem: Subsystem) -> &mut BTreeSet<String> {
        match subsystem {
            Subsystem::Hid => &mut self.hid,
            Subsystem::Serial => &mut self.serial,
            Subsystem::Camera => &mut self.camera,
            Subsystem::Audio => &mut self.audio,
        }
    }

    pub fn is_empty(&self) -> bool {
        Subsystem::ALL.iter().all(|subsystem| !self.has(*subsystem))
    }

    /// Diff this (old) snapshot against a newer one.
    pub fn diff(&self, next: &DevicePresence) -> PresenceDelta {
        let mut delta = PresenceDelta::default();
        for subsystem in Subsystem::ALL {
            let old = self.set_ref(subsystem);
            let new = next.set_ref(subsystem);
            for key in new.difference(old) {
                delta.added.push((subsystem, key.clone()));
            }
            for key in old.difference(new) {
                delta.removed.push((subsystem, key.clone()));
            }
        }
        delta
    }
}

/// Subsystem-level hot-plug changes between two committed snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PresenceDelta {
    pub added: Vec<(Subsystem, String)>,
    pub removed: Vec<(Subsystem, String)>,
}

impl PresenceDelta {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }

    /// True when any identifier was added or removed in `subsystem`.
    pub fn touches(&self, subsystem: Subsystem) -> bool {
        self.added
            .iter()
            .chain(self.removed.iter())
            .any(|(kind, _)| *kind == subsystem)
    }

    pub fn added_in(&self, subsystem: Subsystem) -> Vec<&str> {
        self.added
            .iter()
            .filter(|(kind, _)| *kind == subsystem)
            .map(|(_, key)| key.as_str())
            .collect()
    }

    pub fn removed_in(&self, subsystem: Subsystem) -> Vec<&str> {
        self.removed
            .iter()
            .filter(|(kind, _)| *kind == subsystem)
            .map(|(_, key)| key.as_str())
            .collect()
    }
}

/// Debounces snapped device-presence changes.
///
/// `observe` is fed each poll result with the poll timestamp. A snapshot that
/// differs from [`HotplugTracker::stable`] becomes a pending candidate; it is
/// committed (and the [`PresenceDelta`] returned) once the same snapshot has
/// been observed for at least `debounce` without reverting.
#[derive(Debug, Clone)]
pub struct HotplugTracker {
    poll_interval: Duration,
    debounce: Duration,
    stable: DevicePresence,
    pending: Option<(DevicePresence, Instant)>,
}

impl HotplugTracker {
    /// Build a tracker from a [`SessionConfig`], using the current OS's
    /// debounce window and the unified poll interval.
    pub fn new(config: SessionConfig) -> Self {
        Self {
            poll_interval: Duration::from_millis(config.hotplug_poll_ms.max(1)),
            debounce: Duration::from_millis(config.debounce_for_current_os()),
            stable: DevicePresence::default(),
            pending: None,
        }
    }

    /// Explicit timings (used by tests and by platforms with custom windows).
    pub fn with_timings(poll_interval_ms: u64, debounce_ms: u64) -> Self {
        Self {
            poll_interval: Duration::from_millis(poll_interval_ms.max(1)),
            debounce: Duration::from_millis(debounce_ms),
            stable: DevicePresence::default(),
            pending: None,
        }
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn debounce(&self) -> Duration {
        self.debounce
    }

    /// Last committed (stable) snapshot.
    pub fn stable(&self) -> &DevicePresence {
        &self.stable
    }

    /// Snapshot waiting for its debounce window to elapse.
    pub fn pending(&self) -> Option<&DevicePresence> {
        self.pending.as_ref().map(|(snapshot, _)| snapshot)
    }

    /// True when a poll should run at `now` given the previous poll time.
    /// The first poll (`last_poll == None`) is always due.
    pub fn poll_due(&self, now: Instant, last_poll: Option<Instant>) -> bool {
        match last_poll {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.poll_interval,
        }
    }

    /// Forget the stable snapshot and any pending change (session restart or
    /// selecting a different device).
    pub fn reset(&mut self) {
        self.stable = DevicePresence::default();
        self.pending = None;
    }

    /// Observe a new snapshot at `now`; returns the committed delta when the
    /// change has been stable for the debounce window.
    pub fn observe(&mut self, now: Instant, snapshot: DevicePresence) -> Option<PresenceDelta> {
        if snapshot == self.stable {
            self.pending = None;
            return None;
        }
        match &mut self.pending {
            Some((pending, first_seen)) if *pending == snapshot => {
                if now.saturating_duration_since(*first_seen) >= self.debounce {
                    let previous = std::mem::replace(&mut self.stable, snapshot);
                    self.pending = None;
                    Some(previous.diff(&self.stable))
                } else {
                    None
                }
            }
            _ => {
                if self.debounce.is_zero() {
                    let previous = std::mem::replace(&mut self.stable, snapshot);
                    self.pending = None;
                    Some(previous.diff(&self.stable))
                } else {
                    self.pending = Some((snapshot, now));
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(keys: &[(&str, &str)]) -> DevicePresence {
        let mut presence = DevicePresence::default();
        for (subsystem, key) in keys {
            let subsystem = match *subsystem {
                "hid" => Subsystem::Hid,
                "serial" => Subsystem::Serial,
                "camera" => Subsystem::Camera,
                "audio" => Subsystem::Audio,
                other => panic!("unknown subsystem {other}"),
            };
            presence.set(subsystem, *key);
        }
        presence
    }

    #[test]
    fn presence_diff_reports_added_and_removed_identifiers() {
        let old = presence(&[("serial", "/dev/cu.kvm"), ("camera", "cam-1")]);
        let new = presence(&[
            ("serial", "/dev/cu.kvm"),
            ("camera", "cam-2"),
            ("audio", "audio-1"),
        ]);
        let delta = old.diff(&new);
        assert_eq!(delta.added_in(Subsystem::Camera), vec!["cam-2"]);
        assert_eq!(delta.removed_in(Subsystem::Camera), vec!["cam-1"]);
        assert_eq!(delta.added_in(Subsystem::Audio), vec!["audio-1"]);
        assert!(delta.removed_in(Subsystem::Serial).is_empty());
        assert!(delta.added_in(Subsystem::Serial).is_empty());
        assert!(delta.touches(Subsystem::Camera));
        assert!(!delta.touches(Subsystem::Serial));
        assert!(!delta.touches(Subsystem::Hid));
        assert!(old.diff(&old).is_empty());
    }

    #[test]
    fn tracker_waits_for_debounce_before_committing() {
        let start = Instant::now();
        let mut tracker = HotplugTracker::with_timings(1_000, 400);
        let attached = presence(&[("serial", "/dev/cu.kvm"), ("camera", "cam")]);

        // First observation starts the debounce window.
        assert!(tracker.observe(start, attached.clone()).is_none());
        assert_eq!(tracker.pending(), Some(&attached));
        assert!(tracker.stable().is_empty());

        // Still before the 400 ms window.
        assert!(tracker
            .observe(start + Duration::from_millis(399), attached.clone())
            .is_none());
        assert!(tracker.stable().is_empty());

        // At 400 ms the change commits with the diff against the empty base.
        let delta = tracker
            .observe(start + Duration::from_millis(400), attached.clone())
            .expect("commit at debounce boundary");
        assert_eq!(delta.added_in(Subsystem::Serial), vec!["/dev/cu.kvm"]);
        assert_eq!(delta.added_in(Subsystem::Camera), vec!["cam"]);
        assert_eq!(tracker.stable(), &attached);
        assert!(tracker.pending().is_none());

        // Re-observing the stable snapshot is a no-op.
        assert!(tracker
            .observe(start + Duration::from_secs(2), attached.clone())
            .is_none());
    }

    #[test]
    fn tracker_restarts_debounce_when_snapshot_flaps_and_cancels_on_revert() {
        let start = Instant::now();
        let mut tracker = HotplugTracker::with_timings(1_000, 400);
        let attached = presence(&[("serial", "/dev/cu.kvm")]);
        let absent = DevicePresence::default();

        assert!(tracker.observe(start, attached.clone()).is_none());
        assert!(tracker
            .observe(start + Duration::from_millis(400), attached.clone())
            .is_some());
        assert_eq!(tracker.stable(), &attached);

        // A transient disappearance at t=1s starts a new window.
        assert!(tracker
            .observe(start + Duration::from_secs(1), absent.clone())
            .is_none());
        // The device is back at t=1.2s: candidate reverts and is cancelled.
        assert!(tracker
            .observe(start + Duration::from_millis(1_200), attached.clone())
            .is_none());
        assert!(tracker.pending().is_none());
        assert_eq!(tracker.stable(), &attached);

        // A different snapshot observed mid-window restarts the timer.
        let changed = presence(&[("camera", "other")]);
        assert!(tracker
            .observe(start + Duration::from_secs(2), absent.clone())
            .is_none());
        assert!(tracker
            .observe(start + Duration::from_millis(2_200), changed.clone())
            .is_none());
        // 400 ms after the *second* candidate started, not the first.
        assert!(tracker
            .observe(start + Duration::from_millis(2_500), changed.clone())
            .is_none());
        let delta = tracker
            .observe(start + Duration::from_millis(2_600), changed.clone())
            .expect("second candidate committed");
        assert_eq!(delta.removed_in(Subsystem::Serial), vec!["/dev/cu.kvm"]);
        assert_eq!(delta.added_in(Subsystem::Camera), vec!["other"]);
    }

    #[test]
    fn linux_debounce_requires_at_least_1500_ms() {
        let config = SessionConfig::default();
        let mut tracker =
            HotplugTracker::with_timings(config.hotplug_poll_ms, config.linux_reenumerate_ms);
        assert!(tracker.debounce() >= Duration::from_millis(1_500));
        let start = Instant::now();
        let device = presence(&[("serial", "/dev/cu.kvm")]);
        assert!(tracker.observe(start, device.clone()).is_none());
        assert!(tracker
            .observe(start + Duration::from_millis(1_499), device.clone())
            .is_none());
        assert!(tracker
            .observe(start + Duration::from_millis(1_500), device.clone())
            .is_some());
    }

    #[test]
    fn poll_cadence_is_unified_one_second() {
        let config = SessionConfig::default();
        let tracker = HotplugTracker::new(config);
        assert_eq!(tracker.poll_interval(), Duration::from_millis(1_000));
        let start = Instant::now();
        assert!(tracker.poll_due(start, None));
        assert!(!tracker.poll_due(start + Duration::from_millis(999), Some(start)));
        assert!(tracker.poll_due(start + Duration::from_millis(1_000), Some(start)));
    }

    #[test]
    fn tracker_reset_forces_rediscovery() {
        let start = Instant::now();
        let mut tracker = HotplugTracker::with_timings(1_000, 0);
        let device = presence(&[("serial", "/dev/cu.kvm")]);
        assert!(tracker.observe(start, device.clone()).is_some());
        tracker.reset();
        assert!(tracker.stable().is_empty());
        assert!(tracker.pending().is_none());
        assert!(tracker
            .observe(start + Duration::from_secs(1), device)
            .is_some());
    }
}
