use anyhow::{Result, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use glow::HasContext;
use std::{ffi::c_void, ptr};

type Handle = *mut c_void;
type Status = i32;

// CUDA's public driver ABI; no CUDA toolkit or link-time driver dependency.
#[repr(C)]
struct Copy2d {
    src_x: usize,
    src_y: usize,
    src_type: u32,
    src_host: *const c_void,
    src_device: usize,
    src_array: Handle,
    src_pitch: usize,
    dst_x: usize,
    dst_y: usize,
    dst_type: u32,
    dst_host: Handle,
    dst_device: usize,
    dst_array: Handle,
    dst_pitch: usize,
    width: usize,
    height: usize,
}

struct Driver {
    push: unsafe extern "C" fn(Handle) -> Status,
    pop: unsafe extern "C" fn(*mut Handle) -> Status,
    register: unsafe extern "C" fn(*mut Handle, u32, u32, u32) -> Status,
    unregister: unsafe extern "C" fn(Handle) -> Status,
    map: unsafe extern "C" fn(u32, *mut Handle, Handle) -> Status,
    unmap: unsafe extern "C" fn(u32, *mut Handle, Handle) -> Status,
    array: unsafe extern "C" fn(*mut Handle, Handle, u32, u32) -> Status,
    copy: unsafe extern "C" fn(*const Copy2d) -> Status,
    _library: libloading::Library,
}

fn checked(status: Status, operation: &str) -> Result<()> {
    ensure!(status == 0, "CUDA {operation}: error {status}");
    Ok(())
}

impl Driver {
    fn load() -> Result<Self> {
        unsafe {
            let library = libloading::Library::new("libcuda.so.1")?;
            Ok(Self {
                push: *library.get(b"cuCtxPushCurrent_v2\0")?,
                pop: *library.get(b"cuCtxPopCurrent_v2\0")?,
                register: *library.get(b"cuGraphicsGLRegisterImage\0")?,
                unregister: *library.get(b"cuGraphicsUnregisterResource\0")?,
                map: *library.get(b"cuGraphicsMapResources\0")?,
                unmap: *library.get(b"cuGraphicsUnmapResources\0")?,
                array: *library.get(b"cuGraphicsSubResourceGetMappedArray\0")?,
                copy: *library.get(b"cuMemcpy2D_v2\0")?,
                _library: library,
            })
        }
    }
    fn in_context<T>(&self, context: Handle, f: impl FnOnce() -> Result<T>) -> Result<T> {
        unsafe { checked((self.push)(context), "push context")? };
        let result = f();
        let mut previous = ptr::null_mut();
        let popped = unsafe { checked((self.pop)(&mut previous), "pop context") };
        let result = result?;
        popped?;
        Ok(result)
    }
}

pub struct Textures {
    driver: Driver,
    device: *mut ffi::AVBufferRef,
    context: Handle,
    stream: Handle,
    resources: [Handle; 2],
    shape: (u32, u32),
}

fn device(frame: &Video) -> Result<(*mut ffi::AVBufferRef, ffi::AVCUDADeviceContext)> {
    ensure!(frame.format() == Pixel::CUDA, "CUDA frame required");
    unsafe {
        let reference = (*frame.as_ptr()).hw_frames_ctx;
        ensure!(!reference.is_null(), "missing CUDA frame context");
        let frames = &*(*reference).data.cast::<ffi::AVHWFramesContext>();
        ensure!(
            frames.sw_format == Pixel::NV12.into(),
            "CUDA NV12 frame required"
        );
        let context = &*(*frames.device_ref).data.cast::<ffi::AVHWDeviceContext>();
        Ok((
            frames.device_ref,
            *context.hwctx.cast::<ffi::AVCUDADeviceContext>(),
        ))
    }
}

impl Textures {
    pub fn matches(&self, frame: &Video) -> bool {
        self.shape == (frame.width(), frame.height())
            && device(frame).is_ok_and(|(_, context)| context.cuda_ctx.cast() == self.context)
    }
    pub fn new(gl: &glow::Context, ids: [glow::Texture; 2], frame: &Video) -> Result<Self> {
        let (reference, context) = device(frame)?;
        let driver = Driver::load()?;
        let reference = unsafe { ffi::av_buffer_ref(reference) };
        ensure!(!reference.is_null(), "cannot reference CUDA device");
        let mut result = Self {
            driver,
            device: reference,
            context: context.cuda_ctx.cast(),
            stream: context.stream.cast(),
            resources: [ptr::null_mut(); 2],
            shape: (frame.width(), frame.height()),
        };
        let driver = &result.driver;
        driver.in_context(result.context, || {
            for (i, id) in ids.into_iter().enumerate() {
                unsafe {
                    gl.bind_texture(glow::TEXTURE_2D, Some(id));
                    let (width, height, internal, format) = if i == 0 {
                        (frame.width(), frame.height(), glow::R8, glow::RED)
                    } else {
                        (
                            frame.width().div_ceil(2),
                            frame.height().div_ceil(2),
                            glow::RG8,
                            glow::RG,
                        )
                    };
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        internal as i32,
                        width as i32,
                        height as i32,
                        0,
                        format,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(None),
                    );
                    checked(
                        (driver.register)(
                            &mut result.resources[i],
                            id.0.get(),
                            glow::TEXTURE_2D,
                            2,
                        ),
                        "register texture",
                    )?;
                }
            }
            Ok(())
        })?;
        Ok(result)
    }
    pub fn upload(&mut self, frame: &Video) -> Result<()> {
        ensure!(self.matches(frame), "CUDA texture device or size changed");
        let driver = &self.driver;
        driver.in_context(self.context, || unsafe {
            checked(
                (driver.map)(2, self.resources.as_mut_ptr(), self.stream),
                "map textures",
            )?;
            let copied: Result<()> = (|| {
                for i in 0..2 {
                    let mut array = ptr::null_mut();
                    checked(
                        (driver.array)(&mut array, self.resources[i], 0, 0),
                        "texture array",
                    )?;
                    let mut copy: Copy2d = std::mem::zeroed();
                    copy.src_type = 2;
                    copy.src_device = (*frame.as_ptr()).data[i] as usize;
                    copy.src_pitch = (*frame.as_ptr()).linesize[i].try_into()?;
                    copy.dst_type = 3;
                    copy.dst_array = array;
                    copy.width = frame.width() as usize;
                    copy.height = if i == 0 {
                        frame.height()
                    } else {
                        frame.height().div_ceil(2)
                    } as usize;
                    // Synchronous device copy keeps the decoder surface alive until its last read.
                    checked((driver.copy)(&copy), "copy plane")?;
                }
                Ok(())
            })();
            let unmapped = checked(
                (driver.unmap)(2, self.resources.as_mut_ptr(), self.stream),
                "unmap textures",
            );
            copied?;
            unmapped
        })
    }
}

impl Drop for Textures {
    fn drop(&mut self) {
        let _ = self.driver.in_context(self.context, || {
            for resource in self.resources {
                if !resource.is_null() {
                    unsafe { (self.driver.unregister)(resource) };
                }
            }
            Ok(())
        });
        unsafe { ffi::av_buffer_unref(&mut self.device) };
    }
}

pub struct CaptureTexture {
    driver: Driver,
    device: *mut ffi::AVBufferRef,
    context: Handle,
    stream: Handle,
    resource: Handle,
    shape: (u32, u32),
}

impl CaptureTexture {
    pub unsafe fn new(
        device: *mut ffi::AVBufferRef,
        texture: glow::Texture,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        unsafe {
            let driver = Driver::load()?;
            let device = ffi::av_buffer_ref(device);
            ensure!(!device.is_null(), "cannot reference CUDA capture device");
            let hw = &*(*device).data.cast::<ffi::AVHWDeviceContext>();
            let context = &*hw.hwctx.cast::<ffi::AVCUDADeviceContext>();
            let mut result = Self {
                driver,
                device,
                context: context.cuda_ctx.cast(),
                stream: context.stream.cast(),
                resource: ptr::null_mut(),
                shape: (width, height),
            };
            result.driver.in_context(result.context, || {
                checked(
                    (result.driver.register)(
                        &mut result.resource,
                        texture.0.get(),
                        glow::TEXTURE_2D,
                        1,
                    ),
                    "register capture texture",
                )
            })?;
            Ok(result)
        }
    }
    pub fn copy_to(&mut self, frame: &mut Video) -> Result<()> {
        ensure!(
            frame.format() == Pixel::CUDA && self.shape == (frame.width(), frame.height()),
            "CUDA capture frame dimensions changed"
        );
        unsafe {
            let frames = (*frame.as_ptr()).hw_frames_ctx;
            ensure!(!frames.is_null(), "missing CUDA capture frame pool");
            let frames = &*(*frames).data.cast::<ffi::AVHWFramesContext>();
            let device = &*(*frames.device_ref).data.cast::<ffi::AVHWDeviceContext>();
            let context = &*device.hwctx.cast::<ffi::AVCUDADeviceContext>();
            ensure!(
                frames.sw_format == Pixel::RGBA.into() && context.cuda_ctx.cast() == self.context,
                "incompatible CUDA capture frame pool"
            );
            self.driver.in_context(self.context, || {
                checked(
                    (self.driver.map)(1, &mut self.resource, self.stream),
                    "map capture texture",
                )?;
                let copied = (|| -> Result<()> {
                    let mut array = ptr::null_mut();
                    checked(
                        (self.driver.array)(&mut array, self.resource, 0, 0),
                        "capture array",
                    )?;
                    let mut copy: Copy2d = std::mem::zeroed();
                    copy.src_type = 3;
                    copy.src_array = array;
                    copy.dst_type = 2;
                    copy.dst_device = (*frame.as_ptr()).data[0] as usize;
                    copy.dst_pitch = (*frame.as_ptr()).linesize[0].try_into()?;
                    copy.width = frame.width() as usize * 4;
                    copy.height = frame.height() as usize;
                    checked((self.driver.copy)(&copy), "copy capture texture")
                })();
                let unmapped = checked(
                    (self.driver.unmap)(1, &mut self.resource, self.stream),
                    "unmap capture texture",
                );
                copied?;
                unmapped
            })
        }
    }
}

impl Drop for CaptureTexture {
    fn drop(&mut self) {
        let _ = self.driver.in_context(self.context, || {
            if !self.resource.is_null() {
                unsafe { (self.driver.unregister)(self.resource) };
            }
            Ok(())
        });
        unsafe { ffi::av_buffer_unref(&mut self.device) };
    }
}
