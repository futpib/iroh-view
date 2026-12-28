use anyhow::{Context, Result, bail};
use std::{
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    fs,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::OnceLock,
};

pub const VA_PROFILE_H264_MAIN: c_int = 6;
pub const VA_PROFILE_H264_HIGH: c_int = 7;
pub const VA_PROFILE_H264_CONSTRAINED_BASELINE: c_int = 13;
pub const VA_PROFILE_HEVC_MAIN: c_int = 17;
pub const VA_PROFILE_HEVC_MAIN10: c_int = 18;
pub const VA_PROFILE_HEVC_MAIN444: c_int = 26;
pub const VA_PROFILE_AV1_PROFILE0: c_int = 32;

pub const VA_ENTRYPOINT_VLD: c_int = 1;
pub const VA_ENTRYPOINT_ENC_SLICE: c_int = 6;
pub const VA_ENTRYPOINT_ENC_SLICE_LP: c_int = 8;

const VA_CONFIG_ATTRIB_RATE_CONTROL: c_int = 5;
const VA_CONFIG_ATTRIB_ENC_MAX_SLICES: c_int = 14;
const VA_CONFIG_ATTRIB_ENC_QUALITY_RANGE: c_int = 21;

const VA_RC_CBR: c_uint = 0x0000_0002;
const VA_RC_VBR: c_uint = 0x0000_0004;
const VA_RC_CQP: c_uint = 0x0000_0010;
const VA_ATTRIB_NOT_SUPPORTED: c_uint = 0x8000_0000;

#[repr(C)]
#[derive(Clone, Copy)]
struct VaConfigAttrib {
    kind: c_int,
    value: c_uint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Intel,
    Amd,
    Other,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub path: String,
    pub vendor: Vendor,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeCaps {
    pub entrypoint_normal: bool,
    pub entrypoint_low_power: bool,
    pub lp_vbr: bool,
    pub lp_cbr: bool,
    pub lp_cqp: bool,
    pub normal_vbr: bool,
    pub normal_cbr: bool,
    pub normal_cqp: bool,
    pub max_slices: u32,
    pub quality_range: u32,
}

struct LibVa {
    _va: *mut c_void,
    _va_drm: *mut c_void,
    va_get_display_drm: unsafe extern "C" fn(fd: c_int) -> *mut c_void,
    va_initialize: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int,
    va_terminate: unsafe extern "C" fn(*mut c_void) -> c_int,
    va_query_vendor_string: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    va_max_num_entrypoints: unsafe extern "C" fn(*mut c_void) -> c_int,
    va_query_config_entrypoints:
        unsafe extern "C" fn(*mut c_void, c_int, *mut c_int, *mut c_int) -> c_int,
    va_get_config_attributes:
        unsafe extern "C" fn(*mut c_void, c_int, c_int, *mut VaConfigAttrib, c_int) -> c_int,
}

unsafe impl Send for LibVa {}
unsafe impl Sync for LibVa {}

impl LibVa {
    fn load() -> Option<&'static Self> {
        static LIB: OnceLock<Option<LibVa>> = OnceLock::new();
        LIB.get_or_init(|| unsafe {
            let va = libc::dlopen(c"libva.so.2".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if va.is_null() {
                return None;
            }
            let va_drm =
                libc::dlopen(c"libva-drm.so.2".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if va_drm.is_null() {
                libc::dlclose(va);
                return None;
            }
            macro_rules! sym {
                ($lib:expr, $name:literal) => {{
                    let ptr = libc::dlsym($lib, $name.as_ptr());
                    if ptr.is_null() {
                        libc::dlclose(va_drm);
                        libc::dlclose(va);
                        return None;
                    }
                    std::mem::transmute(ptr)
                }};
            }
            Some(LibVa {
                _va: va,
                _va_drm: va_drm,
                va_get_display_drm: sym!(va_drm, c"vaGetDisplayDRM"),
                va_initialize: sym!(va, c"vaInitialize"),
                va_terminate: sym!(va, c"vaTerminate"),
                va_query_vendor_string: sym!(va, c"vaQueryVendorString"),
                va_max_num_entrypoints: sym!(va, c"vaMaxNumEntrypoints"),
                va_query_config_entrypoints: sym!(va, c"vaQueryConfigEntrypoints"),
                va_get_config_attributes: sym!(va, c"vaGetConfigAttributes"),
            })
        })
        .as_ref()
    }
}

fn classify_vendor(vendor_string: &str) -> Vendor {
    let lower = vendor_string.to_ascii_lowercase();
    if lower.contains("intel") {
        Vendor::Intel
    } else if lower.contains("amd") || lower.contains("radeon") || lower.contains("mesa gallium") {
        Vendor::Amd
    } else {
        Vendor::Other
    }
}

fn is_nvidia_vaapi_bridge(vendor_string: &str) -> bool {
    let lower = vendor_string.to_ascii_lowercase();
    lower.contains("nvdec") || lower.contains("nvidia")
}

struct OpenedDisplay<'a> {
    lib: &'a LibVa,
    fd: c_int,
    display: *mut c_void,
}

impl<'a> OpenedDisplay<'a> {
    fn open(path: &str) -> Result<Self> {
        let lib = LibVa::load().context("libva.so.2 / libva-drm.so.2 unavailable")?;
        let cpath = CString::new(path)?;
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            bail!("cannot open {path}: {}", std::io::Error::last_os_error());
        }
        let display = unsafe { (lib.va_get_display_drm)(fd) };
        if display.is_null() {
            unsafe { libc::close(fd) };
            bail!("vaGetDisplayDRM failed for {path}");
        }
        let (mut major, mut minor) = (0, 0);
        let status = unsafe { (lib.va_initialize)(display, &mut major, &mut minor) };
        if status != 0 {
            unsafe { libc::close(fd) };
            bail!("vaInitialize failed for {path}: {status}");
        }
        Ok(Self { lib, fd, display })
    }

    fn vendor_string(&self) -> String {
        unsafe {
            let ptr = (self.lib.va_query_vendor_string)(self.display);
            if ptr.is_null() {
                String::new()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    fn entrypoints(&self, profile: c_int) -> Vec<c_int> {
        unsafe {
            let max = (self.lib.va_max_num_entrypoints)(self.display);
            if max <= 0 {
                return Vec::new();
            }
            let mut list = vec![0; max as usize];
            let mut count = 0;
            if (self.lib.va_query_config_entrypoints)(
                self.display,
                profile,
                list.as_mut_ptr(),
                &mut count,
            ) == 0
                && count > 0
            {
                list.truncate((count as usize).min(list.len()));
                list
            } else {
                Vec::new()
            }
        }
    }

    fn query_rc(&self, profile: c_int, entrypoint: c_int) -> (bool, bool, bool, u32, u32) {
        let mut attrs = [
            VaConfigAttrib {
                kind: VA_CONFIG_ATTRIB_RATE_CONTROL,
                value: 0,
            },
            VaConfigAttrib {
                kind: VA_CONFIG_ATTRIB_ENC_MAX_SLICES,
                value: 0,
            },
            VaConfigAttrib {
                kind: VA_CONFIG_ATTRIB_ENC_QUALITY_RANGE,
                value: 0,
            },
        ];
        let status = unsafe {
            (self.lib.va_get_config_attributes)(
                self.display,
                profile,
                entrypoint,
                attrs.as_mut_ptr(),
                attrs.len() as c_int,
            )
        };
        if status != 0 {
            return (false, false, false, 1, 0);
        }
        let rc = if attrs[0].value == VA_ATTRIB_NOT_SUPPORTED {
            0
        } else {
            attrs[0].value
        };
        let max_slices = if attrs[1].value == VA_ATTRIB_NOT_SUPPORTED || attrs[1].value == 0 {
            1
        } else {
            attrs[1].value
        };
        let quality_range = if attrs[2].value == VA_ATTRIB_NOT_SUPPORTED {
            0
        } else {
            attrs[2].value
        };
        (
            rc & VA_RC_VBR != 0,
            rc & VA_RC_CBR != 0,
            rc & VA_RC_CQP != 0,
            max_slices,
            quality_range,
        )
    }
}

impl Drop for OpenedDisplay<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.lib.va_terminate)(self.display);
            libc::close(self.fd);
        }
    }
}

pub fn render_node_paths() -> Vec<String> {
    if let Ok(explicit) = std::env::var("IROH_VIEW_VAAPI_DEVICE")
        && !explicit.is_empty()
    {
        return vec![explicit];
    }
    let mut paths: Vec<PathBuf> = fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.as_bytes().starts_with(b"renderD"))
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| path.into_os_string().into_string().ok())
        .collect()
}

pub fn discover_devices() -> Vec<Device> {
    let mut found = Vec::new();
    for path in render_node_paths() {
        let Ok(opened) = OpenedDisplay::open(&path) else {
            continue;
        };
        let vendor_string = opened.vendor_string();
        // Skip nvidia-vaapi-driver: native NVENC/CUDA is much faster and zero-copy.
        if is_nvidia_vaapi_bridge(&vendor_string) {
            continue;
        }
        let vendor = classify_vendor(&vendor_string);
        found.push(Device { path, vendor });
    }
    found
}

fn profiles_for(codec: crate::codec::VideoCodec, bit10: bool, yuv444: bool) -> &'static [c_int] {
    use crate::codec::VideoCodec;
    match codec {
        VideoCodec::H264 => &[
            VA_PROFILE_H264_HIGH,
            VA_PROFILE_H264_MAIN,
            VA_PROFILE_H264_CONSTRAINED_BASELINE,
        ],
        VideoCodec::Hevc => {
            if yuv444 {
                &[VA_PROFILE_HEVC_MAIN444, VA_PROFILE_HEVC_MAIN]
            } else if bit10 {
                &[VA_PROFILE_HEVC_MAIN10]
            } else {
                &[VA_PROFILE_HEVC_MAIN]
            }
        }
        VideoCodec::Av1 => &[VA_PROFILE_AV1_PROFILE0],
    }
}

impl OpenedDisplay<'_> {
    fn probe_encode_caps(
        &self,
        codec: crate::codec::VideoCodec,
        bit10: bool,
        yuv444: bool,
    ) -> EncodeCaps {
        let mut caps = EncodeCaps::default();
        for &profile in profiles_for(codec, bit10, yuv444) {
            let eps = self.entrypoints(profile);
            if eps.is_empty() {
                continue;
            }
            if eps.contains(&VA_ENTRYPOINT_ENC_SLICE_LP) {
                let (vbr, cbr, cqp, slices, qrange) =
                    self.query_rc(profile, VA_ENTRYPOINT_ENC_SLICE_LP);
                caps.entrypoint_low_power = true;
                caps.lp_vbr |= vbr;
                caps.lp_cbr |= cbr;
                caps.lp_cqp |= cqp;
                caps.max_slices = caps.max_slices.max(slices);
                caps.quality_range = caps.quality_range.max(qrange);
            }
            if eps.contains(&VA_ENTRYPOINT_ENC_SLICE) {
                let (vbr, cbr, cqp, slices, qrange) =
                    self.query_rc(profile, VA_ENTRYPOINT_ENC_SLICE);
                caps.entrypoint_normal = true;
                caps.normal_vbr |= vbr;
                caps.normal_cbr |= cbr;
                caps.normal_cqp |= cqp;
                caps.max_slices = caps.max_slices.max(slices);
                caps.quality_range = caps.quality_range.max(qrange);
            }
            if caps.entrypoint_low_power || caps.entrypoint_normal {
                break;
            }
        }
        caps
    }
}

/// Discover non-NVIDIA VAAPI render nodes and probe their encode capabilities in a single
/// `vaInitialize` pass per device, avoiding repeated Mesa/iHD driver initialization on startup.
pub fn discover_encode_devices(
    codec: crate::codec::VideoCodec,
    bit10: bool,
    yuv444: bool,
) -> Vec<(Device, EncodeCaps)> {
    let mut found = Vec::new();
    for path in render_node_paths() {
        let Ok(opened) = OpenedDisplay::open(&path) else {
            continue;
        };
        let vendor_string = opened.vendor_string();
        if is_nvidia_vaapi_bridge(&vendor_string) {
            continue;
        }
        let vendor = classify_vendor(&vendor_string);
        let caps = opened.probe_encode_caps(codec, bit10, yuv444);
        found.push((Device { path, vendor }, caps));
    }
    found
}

#[allow(dead_code)]
pub fn probe_encode_caps(
    device_path: &str,
    codec: crate::codec::VideoCodec,
    bit10: bool,
    yuv444: bool,
) -> EncodeCaps {
    let Ok(opened) = OpenedDisplay::open(device_path) else {
        return EncodeCaps::default();
    };
    opened.probe_encode_caps(codec, bit10, yuv444)
}

pub fn supports_decode(device_path: &str, codec: crate::codec::VideoCodec) -> bool {
    let Ok(opened) = OpenedDisplay::open(device_path) else {
        return false;
    };
    profiles_for(codec, false, false)
        .iter()
        .any(|&p| opened.entrypoints(p).contains(&VA_ENTRYPOINT_VLD))
}

/// Call once at startup (single-threaded, before initializing X11/FFmpeg/Mesa) so Mesa AMD
/// VCN enables low-latency encoding mode, matching Sunshine's Linux configuration.
pub fn configure_process_env() {
    let current = std::env::var("AMD_DEBUG").unwrap_or_default();
    if !current
        .split(',')
        .any(|flag| flag.trim() == "lowlatencyenc")
    {
        let next = if current.is_empty() {
            "lowlatencyenc".to_owned()
        } else {
            format!("{current},lowlatencyenc")
        };
        // SAFETY: Called once at the very start of main() before spawning any threads.
        unsafe { std::env::set_var("AMD_DEBUG", next) };
    }
}
