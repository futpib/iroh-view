//! Platform-independent capture frame, surface format, and damage metadata types shared by host
//! capture backends (X11, Wayland/PipeWire, DRM/KMS, and Win32 DXGI/GDI) and `crate::codec`.

use ffmpeg_next as ff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// X11 DRI3 (`dri3_buffers_from_pixmap`) DMA-BUF snapshot (Intel/AMD Xorg).
    Dri3,
    /// Pure X11 pixmap snapshot (no DRI3 export) for zero-copy `GLX_EXT_texture_from_pixmap`.
    X11Pixmap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceFormat {
    Nv12,
    P010,
    Yuv444p,
}

impl SurfaceFormat {
    pub fn sw_pixel(self) -> ff::format::Pixel {
        match self {
            Self::Nv12 => ff::format::Pixel::NV12,
            Self::P010 => ff::format::Pixel::P010LE,
            Self::Yuv444p => ff::format::Pixel::YUV444P,
        }
    }

    pub fn from_sw_pixel(pixel: ff::format::Pixel) -> Self {
        match pixel {
            ff::format::Pixel::P010LE | ff::format::Pixel::P010BE => Self::P010,
            ff::format::Pixel::YUV444P => Self::Yuv444p,
            _ => Self::Nv12,
        }
    }

    #[allow(dead_code)]
    pub fn plane_count(self) -> usize {
        match self {
            Self::Nv12 | Self::P010 => 2,
            Self::Yuv444p => 3,
        }
    }

    #[allow(dead_code)]
    pub fn plane_dims(self, width: u32, height: u32, plane: usize) -> (u32, u32, usize) {
        match self {
            Self::Nv12 => {
                if plane == 0 {
                    (width, height, width as usize)
                } else {
                    (width.div_ceil(2), height.div_ceil(2), width as usize)
                }
            }
            Self::P010 => {
                if plane == 0 {
                    (width, height, width as usize * 2)
                } else {
                    (width.div_ceil(2), height.div_ceil(2), width as usize * 2)
                }
            }
            Self::Yuv444p => (width, height, width as usize),
        }
    }
}

pub enum CapturedFrame {
    #[cfg(unix)]
    Gpu(crate::capture_gpu::GpuFrame),
    Cpu(ff::frame::Video),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamagePoll {
    pub dirty: bool,
    pub settling: bool,
}
