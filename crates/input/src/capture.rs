//! Pointer capture state machine and host pointer-grab policy.
//!
//! The window layer feeds user intent (toggle capture, pick absolute/relative
//! mouse mode, focus loss, runtime grab failure) into [`PointerCapture`] and
//! applies the resulting [`PointerCaptureState`] to its window: requested
//! cursor grab mode, cursor visibility and which mouse packet mode the router
//! should use.
//!
//! Platform policy follows winit 0.30 besides the plan's requirements:
//! - macOS / Windows: `CursorGrabMode::Locked` is supported → relative works.
//! - Linux X11: winit 0.30 returns `NotSupported` for `Locked`, but raw
//!   `DeviceEvent::MouseMotion` is available and `Confined` keeps the pointer
//!   in the window, so relative still works with `Confined`.
//! - Linux Wayland: pointer lock / relative motion are not reliably available
//!   → relative is reported unsupported and capture automatically falls back
//!   to absolute mode (Spike S12 fallback).

/// Effective mouse packet mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    /// Window coordinates mapped into 0..=4096 (letterbox aware).
    Absolute,
    /// Cursor locked; raw device motion deltas split into i8 reports.
    Relative,
}

impl MouseMode {
    pub fn label(self) -> &'static str {
        match self {
            MouseMode::Absolute => "absolute",
            MouseMode::Relative => "relative",
        }
    }
}

/// Cursor grab requested from the window backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrabMode {
    None,
    Locked,
    Confined,
}

impl GrabMode {
    pub fn label(self) -> &'static str {
        match self {
            GrabMode::None => "none",
            GrabMode::Locked => "locked",
            GrabMode::Confined => "confined",
        }
    }
}

/// Host platform class that determines pointer grab capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlatform {
    MacOs,
    Windows,
    LinuxX11,
    LinuxWayland,
    Other,
}

impl HostPlatform {
    /// Detect the current host platform.
    ///
    /// On Linux, `WAYLAND_DISPLAY` (or `XDG_SESSION_TYPE=wayland`) selects
    /// [`HostPlatform::LinuxWayland`]; anything else is treated as X11.
    pub fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            HostPlatform::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            HostPlatform::Windows
        }
        #[cfg(target_os = "linux")]
        {
            detect_linux_session(
                std::env::var_os("WAYLAND_DISPLAY").as_deref(),
                std::env::var_os("XDG_SESSION_TYPE").as_deref(),
            )
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            HostPlatform::Other
        }
    }
}

/// Pure Linux session detection helper (testable on every host).
pub fn detect_linux_session(
    wayland_display: Option<&std::ffi::OsStr>,
    session_type: Option<&std::ffi::OsStr>,
) -> HostPlatform {
    let has_wayland_display = wayland_display.is_some_and(|value| !value.is_empty());
    let session_is_wayland = session_type
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("wayland"));
    if has_wayland_display || session_is_wayland {
        HostPlatform::LinuxWayland
    } else {
        HostPlatform::LinuxX11
    }
}

/// What relative mouse mode needs from the host window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelativePointerPolicy {
    /// Relative mode can be used on this platform.
    pub supported: bool,
    /// Cursor grab to request when relative mode is active.
    pub grab: GrabMode,
    /// Mode capture falls back to when relative is unavailable.
    pub fallback: MouseMode,
    /// Short human-readable explanation for logs and the UI.
    pub reason: &'static str,
}

/// Pointer grab policy for `platform`.
pub fn relative_pointer_policy(platform: HostPlatform) -> RelativePointerPolicy {
    match platform {
        HostPlatform::MacOs => RelativePointerPolicy {
            supported: true,
            grab: GrabMode::Locked,
            fallback: MouseMode::Absolute,
            reason: "macOS supports CursorGrabMode::Locked",
        },
        HostPlatform::Windows => RelativePointerPolicy {
            supported: true,
            grab: GrabMode::Locked,
            fallback: MouseMode::Absolute,
            reason: "Windows supports CursorGrabMode::Locked",
        },
        HostPlatform::LinuxX11 => RelativePointerPolicy {
            supported: true,
            grab: GrabMode::Confined,
            fallback: MouseMode::Absolute,
            reason: "X11 uses CursorGrabMode::Confined (winit 0.30 rejects Locked)",
        },
        HostPlatform::LinuxWayland => RelativePointerPolicy {
            supported: false,
            grab: GrabMode::None,
            fallback: MouseMode::Absolute,
            reason: "Wayland pointer lock is unavailable; using absolute mode",
        },
        HostPlatform::Other => RelativePointerPolicy {
            supported: false,
            grab: GrabMode::None,
            fallback: MouseMode::Absolute,
            reason: "relative pointer capture is unsupported on this platform",
        },
    }
}

/// Snapshot of what the window and input router should do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerCaptureState {
    /// Input forwarding (keyboard + mouse) is active.
    pub active: bool,
    /// Effective mouse packet mode.
    pub mouse_mode: MouseMode,
    /// Cursor grab to request from the window.
    pub grab: GrabMode,
    /// The user wants relative mode (even if it fell back).
    pub want_relative: bool,
    /// Relative mode was requested but is unavailable or failed.
    pub fallback_active: bool,
}

/// Capture state machine for one preview window.
#[derive(Debug, Clone)]
pub struct PointerCapture {
    platform: HostPlatform,
    policy: RelativePointerPolicy,
    active: bool,
    want_relative: bool,
    relative_failed: bool,
}

impl PointerCapture {
    pub fn new(platform: HostPlatform) -> Self {
        let policy = relative_pointer_policy(platform);
        Self {
            platform,
            policy,
            active: false,
            want_relative: true,
            relative_failed: false,
        }
    }

    pub fn platform(&self) -> HostPlatform {
        self.platform
    }

    pub fn policy(&self) -> RelativePointerPolicy {
        self.policy
    }

    /// Current effective state.
    pub fn state(&self) -> PointerCaptureState {
        let relative_effective =
            self.active && self.want_relative && self.policy.supported && !self.relative_failed;
        if !self.active {
            PointerCaptureState {
                active: false,
                mouse_mode: MouseMode::Absolute,
                grab: GrabMode::None,
                want_relative: self.want_relative,
                fallback_active: self.relative_request_unavailable(),
            }
        } else if relative_effective {
            PointerCaptureState {
                active: true,
                mouse_mode: MouseMode::Relative,
                grab: self.policy.grab,
                want_relative: true,
                fallback_active: false,
            }
        } else {
            PointerCaptureState {
                active: true,
                mouse_mode: MouseMode::Absolute,
                grab: GrabMode::None,
                want_relative: self.want_relative,
                fallback_active: self.relative_request_unavailable(),
            }
        }
    }

    fn relative_request_unavailable(&self) -> bool {
        self.want_relative && (!self.policy.supported || self.relative_failed)
    }

    pub fn is_active(&self) -> bool {
        self.state().active
    }

    pub fn is_relative(&self) -> bool {
        self.state().mouse_mode == MouseMode::Relative
    }

    /// Capture input (no-op when already active).
    pub fn activate(&mut self) -> PointerCaptureState {
        self.active = true;
        self.state()
    }

    /// Release input and any pointer grab.
    pub fn deactivate(&mut self) -> PointerCaptureState {
        self.active = false;
        self.state()
    }

    /// Toggle capture on/off.
    pub fn toggle(&mut self) -> PointerCaptureState {
        self.active = !self.active;
        self.state()
    }

    /// User preference for relative vs absolute mouse mode.
    ///
    /// Asking for relative on a platform where it is unsupported keeps the
    /// effective mode on the fallback (absolute) and reports
    /// [`PointerCaptureState::fallback_active`].
    pub fn set_relative(&mut self, relative: bool) -> PointerCaptureState {
        self.want_relative = relative;
        self.state()
    }

    /// The window backend refused the requested grab: fall back to absolute.
    pub fn grab_failed(&mut self) -> PointerCaptureState {
        self.relative_failed = true;
        self.state()
    }

    /// Allow retrying relative mode (e.g. after re-activating capture).
    pub fn clear_grab_failure(&mut self) -> PointerCaptureState {
        self.relative_failed = false;
        self.state()
    }

    /// Window lost focus: stop capture and drop any grab.
    pub fn focus_lost(&mut self) -> PointerCaptureState {
        self.active = false;
        self.state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn macos_and_windows_use_locked_relative_mode() {
        for platform in [HostPlatform::MacOs, HostPlatform::Windows] {
            let capture = PointerCapture::new(platform);
            let state = capture.state();
            assert!(!state.active);
            assert_eq!(state.grab, GrabMode::None);
            assert_eq!(state.mouse_mode, MouseMode::Absolute);
            assert!(!state.fallback_active);

            let mut capture = capture;
            let state = capture.toggle();
            assert!(state.active);
            assert_eq!(state.mouse_mode, MouseMode::Relative);
            assert_eq!(state.grab, GrabMode::Locked);
            assert!(!state.fallback_active);
            assert!(capture.is_relative());
        }
    }

    #[test]
    fn x11_uses_confined_grab_for_relative_mode() {
        let mut capture = PointerCapture::new(HostPlatform::LinuxX11);
        let state = capture.activate();
        assert!(state.active);
        assert_eq!(state.mouse_mode, MouseMode::Relative);
        assert_eq!(state.grab, GrabMode::Confined);
        assert!(capture.policy().supported);
        assert!(capture.policy().reason.contains("Confined"));
    }

    #[test]
    fn wayland_falls_back_to_absolute_automatically() {
        let mut capture = PointerCapture::new(HostPlatform::LinuxWayland);
        assert!(!capture.policy().supported);
        assert_eq!(capture.policy().fallback, MouseMode::Absolute);

        let state = capture.activate();
        assert!(state.active);
        assert_eq!(state.mouse_mode, MouseMode::Absolute);
        assert_eq!(state.grab, GrabMode::None);
        assert!(state.fallback_active);
        assert!(!capture.is_relative());

        // Explicitly asking for relative on Wayland still stays absolute.
        let state = capture.set_relative(true);
        assert_eq!(state.mouse_mode, MouseMode::Absolute);
        assert!(state.fallback_active);
        assert_eq!(state.grab, GrabMode::None);

        // Choosing absolute is accepted without a fallback flag.
        let state = capture.set_relative(false);
        assert_eq!(state.mouse_mode, MouseMode::Absolute);
        assert!(!state.fallback_active);
    }

    #[test]
    fn user_can_switch_absolute_and_relative_when_supported() {
        let mut capture = PointerCapture::new(HostPlatform::MacOs);
        capture.activate();
        let state = capture.set_relative(false);
        assert!(state.active);
        assert_eq!(state.mouse_mode, MouseMode::Absolute);
        assert_eq!(state.grab, GrabMode::None);
        assert!(!state.fallback_active);

        let state = capture.set_relative(true);
        assert_eq!(state.mouse_mode, MouseMode::Relative);
        assert_eq!(state.grab, GrabMode::Locked);

        // Setting the same value is idempotent.
        assert_eq!(capture.set_relative(true), state);
    }

    #[test]
    fn runtime_grab_failure_falls_back_and_can_be_cleared() {
        let mut capture = PointerCapture::new(HostPlatform::MacOs);
        capture.activate();
        let state = capture.grab_failed();
        assert!(state.active);
        assert_eq!(state.mouse_mode, MouseMode::Absolute);
        assert_eq!(state.grab, GrabMode::None);
        assert!(state.fallback_active);
        assert!(state.want_relative);

        // Clearing the failure restores the requested relative mode.
        let state = capture.clear_grab_failure();
        assert_eq!(state.mouse_mode, MouseMode::Relative);
        assert_eq!(state.grab, GrabMode::Locked);
        assert!(!state.fallback_active);
    }

    #[test]
    fn focus_loss_deactivates_and_releases_grab() {
        let mut capture = PointerCapture::new(HostPlatform::MacOs);
        capture.activate();
        assert!(capture.is_active());
        let state = capture.focus_lost();
        assert!(!state.active);
        assert_eq!(state.grab, GrabMode::None);
        assert_eq!(state.mouse_mode, MouseMode::Absolute);
        // The preferred relative mode is remembered for the next capture.
        assert!(state.want_relative);
        assert!(!state.fallback_active);

        let state = capture.activate();
        assert_eq!(state.mouse_mode, MouseMode::Relative);
        assert_eq!(state.grab, GrabMode::Locked);
    }

    #[test]
    fn linux_session_detection_prefers_wayland_markers() {
        assert_eq!(
            detect_linux_session(Some(OsStr::new("wayland-0")), None),
            HostPlatform::LinuxWayland
        );
        assert_eq!(
            detect_linux_session(None, Some(OsStr::new("wayland"))),
            HostPlatform::LinuxWayland
        );
        assert_eq!(
            detect_linux_session(Some(OsStr::new("")), Some(OsStr::new("x11"))),
            HostPlatform::LinuxX11
        );
        assert_eq!(detect_linux_session(None, None), HostPlatform::LinuxX11);
    }
}
