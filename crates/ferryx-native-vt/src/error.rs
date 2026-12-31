//! Error types and foreign result conversion for the native terminal adapter.

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde_json::json;
use std::ffi::c_int;

use super::sys::types::{
    GHOSTTY_INVALID_VALUE, GHOSTTY_IO_ERROR, GHOSTTY_LIMIT_EXCEEDED, GHOSTTY_NO_VALUE,
    GHOSTTY_OUT_OF_MEMORY, GHOSTTY_OUT_OF_SPACE, GHOSTTY_REJECTED, GHOSTTY_SUCCESS,
};

/// Typed errors emitted by the native terminal engine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NativeTerminalError {
    #[error("Foreign memory allocation failure (OutOfMemory)")]
    OutOfMemory,

    #[error("Invalid value or parameter: {0}")]
    InvalidValue(String),

    #[error("Output buffer out of space")]
    OutOfSpace,

    /// The user typed a search pattern that is not a valid regular expression.
    #[error("Invalid search pattern: {0}")]
    InvalidSearchPattern(String),

    #[error("Requested value does not exist (NoValue)")]
    NoValue,

    /// The session has no mounted compositor surface: it was detached or closed before this
    /// request arrived. Geometry updates racing a tab switch land here and are benign.
    #[error("Native terminal session {0} has no attached surface")]
    SessionDetached(String),

    #[error("I/O error across FFI boundary: {0}")]
    IoError(String),

    #[error("Encoded input exceeded configured limit")]
    LimitExceeded,

    #[error("Operation rejected by security policy: {0}")]
    Rejected(String),

    #[error("Invalid terminal dimensions: cols={0}, rows={1} (both must be > 0)")]
    InvalidDimensions(u16, u16),

    #[error("Invalid UTF-8 sequence returned from native terminal: {0}")]
    InvalidUtf8(String),

    #[error("Unexpected foreign enum/error code across ABI: {0}")]
    ForeignErrorCode(i32),

    #[error("GPU adapter request failed: {0}")]
    GpuAdapterUnavailable(String),

    #[error("GPU device request failed: {0}")]
    GpuDeviceUnavailable(String),

    /// The adapter exists but cannot present to a window surface (e.g. a software fallback
    /// adapter on a driverless Linux host reports no usable surface formats).
    #[error("GPU surface presentation unsupported: {0}")]
    GpuSurfaceUnsupported(String),

    #[error("GPU render pipeline error: {0}")]
    GpuPipelineError(String),

    #[error("GPU buffer or readback error: {0}")]
    GpuBufferError(String),
}

impl NativeTerminalError {
    /// Maps a raw C ABI return code (`c_int`) to `Result<(), NativeTerminalError>`.
    pub fn from_c_result(res: c_int, context: &'static str) -> Result<(), Self> {
        match res {
            GHOSTTY_SUCCESS => Ok(()),
            GHOSTTY_OUT_OF_MEMORY => Err(Self::OutOfMemory),
            GHOSTTY_INVALID_VALUE => Err(Self::InvalidValue(format!("Invalid value in {context}"))),
            GHOSTTY_OUT_OF_SPACE => Err(Self::OutOfSpace),
            GHOSTTY_NO_VALUE => Err(Self::NoValue),
            GHOSTTY_IO_ERROR => Err(Self::IoError(format!("I/O error in {context}"))),
            GHOSTTY_LIMIT_EXCEEDED => Err(Self::LimitExceeded),
            GHOSTTY_REJECTED => Err(Self::Rejected(format!("Rejected in {context}"))),
            other => Err(Self::ForeignErrorCode(other)),
        }
    }

    /// Decodes a raw foreign byte into a safe Rust `bool`, rejecting invalid representations.
    pub fn decode_c_bool(val: u8, context: &'static str) -> Result<bool, Self> {
        match val {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(Self::InvalidValue(format!(
                "Invalid foreign boolean byte {other:#x} in {context}"
            ))),
        }
    }
}

impl From<NativeTerminalError> for IpcError {
    fn from(error: NativeTerminalError) -> Self {
        let message = error.to_string();
        let code = match error {
            // A pane whose surface was released races its own in-flight geometry updates during a
            // tab switch. The frontend recognises this code and drops the update silently.
            NativeTerminalError::SessionDetached(_) => IpcErrorCode::SessionNotFound,
            NativeTerminalError::GpuAdapterUnavailable(_)
            | NativeTerminalError::GpuDeviceUnavailable(_)
            | NativeTerminalError::GpuSurfaceUnsupported(_) => {
                return Self::new(IpcErrorCode::NativeRendererUnavailable, message)
                    .with_details(json!({ "source": "wgpu", "kind": "renderer_unavailable" }));
            }
            _ => IpcErrorCode::InternalError,
        };
        Self::new(code, message)
    }
}
