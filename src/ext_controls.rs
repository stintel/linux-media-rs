//! Memory-safe construction and submission of V4L2 extended controls.

use std::fmt;
use std::os::fd::{AsRawFd, BorrowedFd};

use linux_media_sys as media;

use crate::ioctl;

/// Owned value carried by one V4L2 extended control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtControlValue {
    /// Inline signed 32-bit control value.
    I32(i32),
    /// Fully initialized bytes for one pointer-backed control payload.
    Payload(Vec<u8>),
}

/// One owned, memory-safe V4L2 extended control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtControl {
    id: u32,
    value: ExtControlValue,
}

impl ExtControl {
    /// Creates an inline signed 32-bit control.
    #[must_use]
    pub const fn i32(id: u32, value: i32) -> Self {
        Self {
            id,
            value: ExtControlValue::I32(value),
        }
    }

    /// Creates an owned pointer-backed payload control.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty payload or one whose byte length does not
    /// fit the V4L2 `u32` size field.
    pub fn payload(id: u32, payload: Vec<u8>) -> Result<Self, ExtControlBuildError> {
        if payload.is_empty() {
            return Err(ExtControlBuildError::EmptyPayload { id });
        }
        u32::try_from(payload.len()).map_err(|_| ExtControlBuildError::PayloadTooLarge {
            id,
            bytes: payload.len(),
        })?;
        Ok(Self {
            id,
            value: ExtControlValue::Payload(payload),
        })
    }

    /// Returns the V4L2 control identifier.
    #[must_use]
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// Returns the owned control value.
    #[must_use]
    pub const fn value(&self) -> &ExtControlValue {
        &self.value
    }
}

/// Destination selected for `VIDIOC_S_EXT_CTRLS`.
#[derive(Debug, Clone, Copy)]
pub enum ExtControlWhich<'a> {
    /// Set the file handle's current controls.
    Current,
    /// Attach controls to the borrowed media request.
    Request(BorrowedFd<'a>),
}

/// Invalid owned extended-control payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtControlBuildError {
    /// Pointer-backed controls must carry at least one byte.
    EmptyPayload { id: u32 },
    /// The payload length cannot be represented by V4L2.
    PayloadTooLarge { id: u32, bytes: usize },
}

impl fmt::Display for ExtControlBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPayload { id } => {
                write!(formatter, "V4L2 control {id:#010x} has an empty payload")
            }
            Self::PayloadTooLarge { id, bytes } => write!(
                formatter,
                "V4L2 control {id:#010x} payload has {bytes} bytes, exceeding u32"
            ),
        }
    }
}

impl std::error::Error for ExtControlBuildError {}

/// Failure to construct or submit an extended-control batch.
#[derive(Debug)]
pub enum SetExtControlsError {
    /// The number of controls cannot be represented by V4L2.
    TooManyControls { count: usize },
    /// A payload length changed after its checked construction.
    InvalidPayload(ExtControlBuildError),
    /// The kernel rejected the ioctl and reported the failing batch index.
    Ioctl {
        error_idx: u32,
        source: crate::error::Error,
    },
}

impl fmt::Display for SetExtControlsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyControls { count } => {
                write!(
                    formatter,
                    "V4L2 control batch has {count} entries, exceeding u32"
                )
            }
            Self::InvalidPayload(error) => error.fmt(formatter),
            Self::Ioctl { error_idx, source } => {
                write!(
                    formatter,
                    "V4L2 extended control {error_idx} failed: {source}"
                )
            }
        }
    }
}

impl std::error::Error for SetExtControlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidPayload(error) => Some(error),
            Self::Ioctl { source, .. } => Some(source),
            Self::TooManyControls { .. } => None,
        }
    }
}

/// Atomically sets an owned batch of V4L2 extended controls.
///
/// Payload pointers are constructed only inside this function and remain
/// backed by their owning [`ExtControl`] values for the complete synchronous
/// ioctl. Request descriptors stay lifetime-bound through [`BorrowedFd`].
///
/// # Errors
///
/// Returns a checked construction error or the kernel ioctl error.
pub fn set_ext_controls(
    video_fd: BorrowedFd<'_>,
    which: ExtControlWhich<'_>,
    controls: &mut [ExtControl],
) -> Result<(), SetExtControlsError> {
    let count =
        u32::try_from(controls.len()).map_err(|_| SetExtControlsError::TooManyControls {
            count: controls.len(),
        })?;
    let mut raw = Vec::with_capacity(controls.len());
    for control in controls {
        // Initialize the complete union storage before writing the active
        // member. `value` is narrower than the union on every supported ABI,
        // and `ptr` is narrower on 32-bit ABIs.
        let mut union = media::v4l2_ext_control__bindgen_ty_1 { value64: 0 };
        let value = match &mut control.value {
            ExtControlValue::I32(value) => {
                union.value = *value;
                union
            }
            ExtControlValue::Payload(payload) => {
                let size = u32::try_from(payload.len()).map_err(|_| {
                    SetExtControlsError::InvalidPayload(ExtControlBuildError::PayloadTooLarge {
                        id: control.id,
                        bytes: payload.len(),
                    })
                })?;
                if size == 0 {
                    return Err(SetExtControlsError::InvalidPayload(
                        ExtControlBuildError::EmptyPayload { id: control.id },
                    ));
                }
                union.ptr = payload.as_mut_ptr().cast();
                raw.push(media::v4l2_ext_control {
                    id: control.id,
                    size,
                    reserved2: [0],
                    __bindgen_anon_1: union,
                });
                continue;
            }
        };
        raw.push(media::v4l2_ext_control {
            id: control.id,
            size: 0,
            reserved2: [0],
            __bindgen_anon_1: value,
        });
    }

    let (which_value, request_fd) = match which {
        ExtControlWhich::Current => (media::V4L2_CTRL_WHICH_CUR_VAL, 0),
        ExtControlWhich::Request(request) => {
            (media::V4L2_CTRL_WHICH_REQUEST_VAL, request.as_raw_fd())
        }
    };
    let mut batch = media::v4l2_ext_controls {
        __bindgen_anon_1: media::v4l2_ext_controls__bindgen_ty_1 { which: which_value },
        count,
        error_idx: 0,
        request_fd,
        reserved: [0],
        controls: raw.as_mut_ptr(),
    };

    // SAFETY: `batch.controls` addresses `raw`, whose payload pointers in turn
    // address owned vectors in `controls`. Both remain alive and immovable for
    // the complete synchronous ioctl. `video_fd` and a request fd, when used,
    // are lifetime-bound borrowed descriptors.
    unsafe { ioctl!(video_fd, media::VIDIOC_S_EXT_CTRLS, &mut batch) }.map_err(|source| {
        SetExtControlsError::Ioctl {
            error_idx: batch.error_idx,
            source,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{ExtControl, ExtControlBuildError, ExtControlValue};

    #[test]
    fn payload_rejects_empty_bytes() {
        assert_eq!(
            ExtControl::payload(7, Vec::new()),
            Err(ExtControlBuildError::EmptyPayload { id: 7 })
        );
    }

    #[test]
    fn payload_retains_its_owned_bytes() {
        let control = ExtControl::payload(9, vec![1, 2, 3]).expect("valid payload");
        assert_eq!(control.id(), 9);
        assert_eq!(control.value(), &ExtControlValue::Payload(vec![1, 2, 3]));
    }
}
