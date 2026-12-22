//! Video input status polling wrapper (`op_video_status_poller_t`).

use std::ptr;

use openterface_kvm_essential_core_sys as sys;

use crate::chip::VideoChipController;
use crate::status::{check, CoreError, CoreResult};

/// Owned copy of `op_video_input_status_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VideoInputStatus {
    pub hdmi_connected: bool,
    pub width: u16,
    pub height: u16,
    pub fps_milli: u32,
    pub pixel_clock_khz: u32,
}

impl VideoInputStatus {
    fn from_raw(raw: &sys::op_video_input_status_t) -> Self {
        Self {
            hdmi_connected: raw.hdmi_connected != 0,
            width: raw.width,
            height: raw.height,
            fps_milli: raw.fps_milli,
            pixel_clock_khz: raw.pixel_clock_khz,
        }
    }
}

/// RAII wrapper for `op_video_status_poller_t`.
///
/// The poller holds a pointer to the controller; keep the controller (and its
/// session) alive longer than the poller.
pub struct VideoStatusPoller {
    raw: *mut sys::op_video_status_poller_t,
}

impl VideoStatusPoller {
    pub fn create(controller: &VideoChipController) -> CoreResult<Self> {
        let mut raw = ptr::null_mut();
        check(unsafe { sys::op_video_status_poller_create(controller.as_ptr(), &mut raw) })?;
        if raw.is_null() {
            return Err(CoreError::Ffi("null video status poller"));
        }
        Ok(Self { raw })
    }

    pub fn poll(&self) -> CoreResult<VideoInputStatus> {
        let mut raw = unsafe { std::mem::zeroed::<sys::op_video_input_status_t>() };
        check(unsafe { sys::op_video_status_poller_poll(self.raw, &mut raw) })?;
        Ok(VideoInputStatus::from_raw(&raw))
    }
}

impl Drop for VideoStatusPoller {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { sys::op_video_status_poller_destroy(self.raw) };
            self.raw = ptr::null_mut();
        }
    }
}
