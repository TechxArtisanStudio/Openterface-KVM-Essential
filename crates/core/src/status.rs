//! Core status code mapping and error types.

use std::fmt;

use openterface_kvm_essential_core_sys as sys;

/// Safe mapping of `op_status_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    Ok,
    InvalidArgument,
    NotSupported,
    NotFound,
    Io,
    Timeout,
    Busy,
    Uninitialized,
    Unknown(u32),
}

impl Status {
    pub fn from_raw(raw: sys::op_status_t) -> Self {
        match raw {
            sys::OP_STATUS_OK => Status::Ok,
            sys::OP_STATUS_INVALID_ARGUMENT => Status::InvalidArgument,
            sys::OP_STATUS_NOT_SUPPORTED => Status::NotSupported,
            sys::OP_STATUS_NOT_FOUND => Status::NotFound,
            sys::OP_STATUS_IO_ERROR => Status::Io,
            sys::OP_STATUS_TIMEOUT => Status::Timeout,
            sys::OP_STATUS_BUSY => Status::Busy,
            sys::OP_STATUS_UNINITIALIZED => Status::Uninitialized,
            other => Status::Unknown(other),
        }
    }

    pub fn to_raw(self) -> sys::op_status_t {
        match self {
            Status::Ok => sys::OP_STATUS_OK,
            Status::InvalidArgument => sys::OP_STATUS_INVALID_ARGUMENT,
            Status::NotSupported => sys::OP_STATUS_NOT_SUPPORTED,
            Status::NotFound => sys::OP_STATUS_NOT_FOUND,
            Status::Io => sys::OP_STATUS_IO_ERROR,
            Status::Timeout => sys::OP_STATUS_TIMEOUT,
            Status::Busy => sys::OP_STATUS_BUSY,
            Status::Uninitialized => sys::OP_STATUS_UNINITIALIZED,
            Status::Unknown(raw) => raw,
        }
    }

    pub fn is_ok(self) -> bool {
        self == Status::Ok
    }

    pub fn label(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::InvalidArgument => "invalid argument",
            Status::NotSupported => "not supported",
            Status::NotFound => "not found",
            Status::Io => "io error",
            Status::Timeout => "timeout",
            Status::Busy => "busy",
            Status::Uninitialized => "uninitialized",
            Status::Unknown(_) => "unknown",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Status::Unknown(code) => write!(f, "unknown status {}", code),
            other => f.write_str(other.label()),
        }
    }
}

impl std::error::Error for Status {}

/// Error returned by safe Core wrappers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("core returned status: {0}")]
    Status(Status),
    #[error("ffi invariant violated: {0}")]
    Ffi(&'static str),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

pub type CoreResult<T> = Result<T, CoreError>;

impl From<Status> for CoreError {
    fn from(status: Status) -> Self {
        CoreError::Status(status)
    }
}

/// Convert a raw `op_status_t` into `Ok(())` or an error.
pub fn check(raw: sys::op_status_t) -> CoreResult<()> {
    match Status::from_raw(raw) {
        Status::Ok => Ok(()),
        status => Err(CoreError::Status(status)),
    }
}
