//! Memory-safe multi-planar V4L2 format negotiation.
//!
//! The preserving setter starts from `VIDIOC_G_FMT` and changes only the
//! requested dimensions and pixel format. This is important for stateless
//! decoders because the driver-derived colorimetry fields must survive a
//! userspace CAPTURE format choice.

use std::fmt;
use std::os::fd::{AsRawFd, BorrowedFd};

use linux_media_sys as media;

use crate::ioctl;

/// One V4L2 multi-planar queue selected for format negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoMplaneQueue {
    /// Decoded or captured frames produced by the device.
    Capture,
    /// Encoded or source frames consumed by the device.
    Output,
}

impl VideoMplaneQueue {
    const fn raw(self) -> u32 {
        match self {
            Self::Capture => media::v4l2_buf_type_V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            Self::Output => media::v4l2_buf_type_V4L2_BUF_TYPE_VIDEO_OUTPUT_MPLANE,
        }
    }
}

/// Driver-reported byte layout of one V4L2 memory plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPlaneLayout {
    /// Required backing allocation length.
    pub size_image: u32,
    /// Bytes between adjacent image rows.
    pub bytes_per_line: u32,
}

/// Safe snapshot of a multi-planar V4L2 pixel format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoMplaneFormat {
    /// Driver-adjusted allocation width.
    pub width: u32,
    /// Driver-adjusted allocation height.
    pub height: u32,
    /// V4L2 fourcc.
    pub pixel_format: u32,
    /// Raw `v4l2_field` value.
    pub field: u32,
    /// Raw `v4l2_colorspace` value.
    pub colorspace: u32,
    /// Raw `v4l2_ycbcr_encoding` value.
    pub ycbcr_encoding: u8,
    /// Raw `v4l2_quantization` value.
    pub quantization: u8,
    /// Raw `v4l2_xfer_func` value.
    pub transfer_function: u8,
    /// Raw multi-planar format flags.
    pub flags: u8,
    /// Driver-returned V4L2 memory-plane layouts.
    pub planes: Vec<VideoPlaneLayout>,
}

/// Failure to query, preserve, or set a multi-planar V4L2 format.
#[derive(Debug)]
pub enum VideoFormatError {
    /// The driver returned more planes than the kernel structure can contain.
    UnexpectedPlaneCount { count: usize, maximum: usize },
    /// A format ioctl failed.
    Ioctl {
        operation: &'static str,
        source: crate::error::Error,
    },
}

impl fmt::Display for VideoFormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedPlaneCount { count, maximum } => write!(
                formatter,
                "V4L2 returned {count} memory planes, exceeding structure capacity {maximum}"
            ),
            Self::Ioctl { operation, source } => {
                write!(formatter, "V4L2 {operation} failed: {source}")
            }
        }
    }
}

impl std::error::Error for VideoFormatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Ioctl { source, .. } => Some(source),
            Self::UnexpectedPlaneCount { .. } => None,
        }
    }
}

/// Returns the active format of one multi-planar queue.
///
/// # Errors
///
/// Returns a typed ioctl or malformed-driver-result error.
pub fn get_video_mplane_format(
    video_fd: BorrowedFd<'_>,
    queue: VideoMplaneQueue,
) -> Result<VideoMplaneFormat, VideoFormatError> {
    let raw = get_raw_format(video_fd, queue)?;
    decode_format(&raw)
}

/// Sets width, height, and fourcc while preserving semantic format fields.
///
/// The function first performs `VIDIOC_G_FMT`, mutates only the three named
/// values, and submits that complete structure with `VIDIOC_S_FMT`. Color
/// space, YCbCr encoding, quantization, transfer function, field order, and
/// flags are retained. CAPTURE plane layout hints are retained too. OUTPUT
/// plane layout hints are cleared because coded-format drivers derive a new
/// `sizeimage` from the requested dimensions only when userspace passes zero.
///
/// # Errors
///
/// Returns a typed query, set, or malformed-driver-result error.
pub fn set_video_mplane_format_preserving(
    video_fd: BorrowedFd<'_>,
    queue: VideoMplaneQueue,
    width: u32,
    height: u32,
    pixel_format: u32,
) -> Result<VideoMplaneFormat, VideoFormatError> {
    let mut raw = get_raw_format(video_fd, queue)?;
    // SAFETY: `get_raw_format` sets the multi-planar queue type before the
    // ioctl, so `pix_mp` is the active union member returned by the kernel.
    let mut pixel = unsafe { raw.fmt.pix_mp };
    pixel.width = width;
    pixel.height = height;
    pixel.pixelformat = pixel_format;
    if queue == VideoMplaneQueue::Output {
        clear_output_plane_hints(&mut pixel.plane_fmt);
    }
    raw.fmt = media::v4l2_format__bindgen_ty_1 { pix_mp: pixel };
    // SAFETY: `raw` is fully initialized, has the matching multi-planar type,
    // and remains alive for the complete synchronous ioctl.
    unsafe { ioctl!(video_fd, media::VIDIOC_S_FMT, &mut raw) }.map_err(|source| {
        VideoFormatError::Ioctl {
            operation: "VIDIOC_S_FMT",
            source,
        }
    })?;
    decode_format(&raw)
}

fn clear_output_plane_hints(planes: &mut [media::v4l2_plane_pix_format]) {
    planes.fill(media::v4l2_plane_pix_format {
        sizeimage: 0,
        bytesperline: 0,
        reserved: [0; 6],
    });
}

fn get_raw_format(
    video_fd: BorrowedFd<'_>,
    queue: VideoMplaneQueue,
) -> Result<media::v4l2_format, VideoFormatError> {
    let mut raw = media::v4l2_format {
        type_: queue.raw(),
        fmt: media::v4l2_format__bindgen_ty_1 { raw_data: [0; 200] },
    };
    // SAFETY: `raw` is fully initialized with a supported multi-planar queue
    // type and remains valid for the complete synchronous ioctl.
    unsafe { ioctl!(video_fd, media::VIDIOC_G_FMT, &mut raw) }.map_err(|source| {
        VideoFormatError::Ioctl {
            operation: "VIDIOC_G_FMT",
            source,
        }
    })?;
    Ok(raw)
}

fn decode_format(raw: &media::v4l2_format) -> Result<VideoMplaneFormat, VideoFormatError> {
    // SAFETY: callers construct or obtain `raw` with one of the two
    // multi-planar queue types, for which `pix_mp` is the active union member.
    let pixel = unsafe { raw.fmt.pix_mp };
    let count = usize::from(pixel.num_planes);
    if count > pixel.plane_fmt.len() {
        return Err(VideoFormatError::UnexpectedPlaneCount {
            count,
            maximum: pixel.plane_fmt.len(),
        });
    }
    let planes = pixel
        .plane_fmt
        .iter()
        .take(count)
        .map(|plane| VideoPlaneLayout {
            size_image: plane.sizeimage,
            bytes_per_line: plane.bytesperline,
        })
        .collect();
    // SAFETY: YCbCr is the relevant encoding union member for the appliance's
    // YUV decoder formats. Its storage is one byte and always initialized by
    // the zeroed input/kernel output structure.
    let ycbcr_encoding = unsafe { pixel.__bindgen_anon_1.ycbcr_enc };
    Ok(VideoMplaneFormat {
        width: pixel.width,
        height: pixel.height,
        pixel_format: pixel.pixelformat,
        field: pixel.field,
        colorspace: pixel.colorspace,
        ycbcr_encoding,
        quantization: pixel.quantization,
        transfer_function: pixel.xfer_func,
        flags: pixel.flags,
        planes,
    })
}

#[cfg(test)]
mod tests {
    use linux_media_sys as media;

    use super::clear_output_plane_hints;

    #[test]
    fn output_layout_hints_are_cleared_for_driver_recalculation() {
        let stale = media::v4l2_plane_pix_format {
            sizeimage: 8_192,
            bytesperline: 512,
            reserved: [7; 6],
        };
        let mut planes = [stale; media::VIDEO_MAX_PLANES as usize];

        clear_output_plane_hints(&mut planes);

        assert!(planes.iter().all(|plane| {
            let size_image = plane.sizeimage;
            let bytes_per_line = plane.bytesperline;
            let reserved = plane.reserved;
            size_image == 0 && bytes_per_line == 0 && reserved == [0; 6]
        }));
    }
}
