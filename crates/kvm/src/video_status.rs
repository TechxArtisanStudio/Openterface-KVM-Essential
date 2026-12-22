//! Video input status polling helpers.
//!
//! Core's `op_video_status_poller_*` (wrapped by `ChipSession::poll_input_status`)
//! produces the current input status; this module owns the polling cadence
//! (default 1 s, configurable) and the pure state machine that turns
//! successive status snapshots into HDMI / resolution / frame-rate events.

use std::time::Duration;

use openterface_kvm_essential_core::VideoInputStatus;

/// Default interval between input status polls.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Change event published by [`InputStatusMonitor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoStatusEvent {
    /// HDMI cable connected or disconnected.
    HdmiChanged { connected: bool },
    /// Active input resolution changed while connected.
    ResolutionChanged { width: u16, height: u16 },
    /// Input frame rate changed while connected (milli-fps).
    FpsChanged { fps_milli: u32 },
}

impl VideoStatusEvent {
    /// Short variant name for logs/diagnostics.
    pub fn name(&self) -> &'static str {
        match self {
            VideoStatusEvent::HdmiChanged { .. } => "hdmi_changed",
            VideoStatusEvent::ResolutionChanged { .. } => "resolution_changed",
            VideoStatusEvent::FpsChanged { .. } => "fps_changed",
        }
    }
}

/// Polling cadence + change detection over [`VideoInputStatus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputStatusMonitor {
    interval: Duration,
    last_status: Option<VideoInputStatus>,
    last_connected: bool,
    last_width: u16,
    last_height: u16,
    last_fps_milli: u32,
}

impl Default for InputStatusMonitor {
    fn default() -> Self {
        Self::new(DEFAULT_POLL_INTERVAL)
    }
}

impl InputStatusMonitor {
    /// Create a monitor polling every `interval`.
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_status: None,
            last_connected: false,
            last_width: 0,
            last_height: 0,
            last_fps_milli: 0,
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    /// True when `elapsed_since_last_poll` reaches the configured interval.
    pub fn is_due(&self, elapsed_since_last_poll: Duration) -> bool {
        elapsed_since_last_poll >= self.interval
    }

    pub fn last_status(&self) -> Option<VideoInputStatus> {
        self.last_status
    }

    pub fn is_connected(&self) -> bool {
        self.last_connected
    }

    /// Feed the latest polled status and return the events it produced.
    ///
    /// - The first connected sample emits HDMI + resolution + FPS events.
    /// - A disconnected sample emits `HdmiChanged { connected: false }` and
    ///   resets the cached resolution/FPS so a reconnect reports them again.
    /// - Unchanged connected samples emit nothing.
    pub fn update(&mut self, status: VideoInputStatus) -> Vec<VideoStatusEvent> {
        let mut events = Vec::new();
        if status.hdmi_connected != self.last_connected {
            events.push(VideoStatusEvent::HdmiChanged {
                connected: status.hdmi_connected,
            });
        }
        if status.hdmi_connected {
            if status.width != self.last_width || status.height != self.last_height {
                events.push(VideoStatusEvent::ResolutionChanged {
                    width: status.width,
                    height: status.height,
                });
            }
            if status.fps_milli != self.last_fps_milli {
                events.push(VideoStatusEvent::FpsChanged {
                    fps_milli: status.fps_milli,
                });
            }
            self.last_width = status.width;
            self.last_height = status.height;
            self.last_fps_milli = status.fps_milli;
        } else {
            self.last_width = 0;
            self.last_height = 0;
            self.last_fps_milli = 0;
        }
        self.last_connected = status.hdmi_connected;
        self.last_status = Some(status);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(connected: bool, width: u16, height: u16, fps_milli: u32) -> VideoInputStatus {
        VideoInputStatus {
            hdmi_connected: connected,
            width,
            height,
            fps_milli,
            pixel_clock_khz: 148_500,
        }
    }

    #[test]
    fn default_interval_is_one_second_and_configurable() {
        let monitor = InputStatusMonitor::default();
        assert_eq!(monitor.interval(), Duration::from_secs(1));
        assert!(monitor.is_due(Duration::from_secs(1)));
        assert!(!monitor.is_due(Duration::from_millis(999)));

        let mut monitor = InputStatusMonitor::new(Duration::from_millis(250));
        assert!(monitor.is_due(Duration::from_millis(250)));
        assert!(!monitor.is_due(Duration::from_millis(249)));
        monitor.set_interval(Duration::from_secs(2));
        assert_eq!(monitor.interval(), Duration::from_secs(2));
        assert!(!monitor.is_due(Duration::from_secs(1)));
    }

    #[test]
    fn reports_connect_resolution_fps_and_disconnect_events() {
        let mut monitor = InputStatusMonitor::default();
        assert!(monitor.update(status(false, 0, 0, 0)).is_empty());
        assert!(!monitor.is_connected());

        let events = monitor.update(status(true, 1920, 1080, 60_000));
        assert_eq!(
            events,
            vec![
                VideoStatusEvent::HdmiChanged { connected: true },
                VideoStatusEvent::ResolutionChanged {
                    width: 1920,
                    height: 1080
                },
                VideoStatusEvent::FpsChanged { fps_milli: 60_000 },
            ]
        );
        assert!(monitor.update(status(true, 1920, 1080, 60_000)).is_empty());

        let events = monitor.update(status(true, 1920, 1080, 30_000));
        assert_eq!(
            events,
            vec![VideoStatusEvent::FpsChanged { fps_milli: 30_000 }]
        );

        let events = monitor.update(status(true, 1280, 720, 30_000));
        assert_eq!(
            events,
            vec![VideoStatusEvent::ResolutionChanged {
                width: 1280,
                height: 720
            }]
        );

        let events = monitor.update(status(false, 0, 0, 0));
        assert_eq!(
            events,
            vec![VideoStatusEvent::HdmiChanged { connected: false }]
        );
        assert!(!monitor.is_connected());

        // Reconnect at the previous resolution reports it again because the
        // disconnect reset the cached resolution/FPS.
        let events = monitor.update(status(true, 1280, 720, 30_000));
        assert_eq!(
            events,
            vec![
                VideoStatusEvent::HdmiChanged { connected: true },
                VideoStatusEvent::ResolutionChanged {
                    width: 1280,
                    height: 720
                },
                VideoStatusEvent::FpsChanged { fps_milli: 30_000 },
            ]
        );
        assert_eq!(
            events
                .iter()
                .map(VideoStatusEvent::name)
                .collect::<Vec<_>>(),
            vec!["hdmi_changed", "resolution_changed", "fps_changed"]
        );
    }

    #[test]
    fn first_connected_sample_with_zeros_still_emits_events() {
        let mut monitor = InputStatusMonitor::new(Duration::from_millis(100));
        let events = monitor.update(status(true, 0, 0, 0));
        assert_eq!(
            events,
            vec![VideoStatusEvent::HdmiChanged { connected: true }]
        );
        assert!(monitor.is_connected());
        assert_eq!(monitor.last_status(), Some(status(true, 0, 0, 0)));
    }
}
