use anyhow::{Context, Result, ensure};
use glow::HasContext;
use khronos_egl as egl;
use std::{ffi::c_void, ptr};

pub struct Egl {
    api: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    config: egl::Config,
    context: Option<egl::Context>,
    surface: Option<egl::Surface>,
    bind_egl_image: Option<unsafe extern "system" fn(u32, *const c_void)>,
}

impl Egl {
    pub fn new_wayland(
        wl_display: *mut c_void,
        wl_egl_window: *mut c_void,
    ) -> Result<(Self, glow::Context)> {
        const EGL_PLATFORM_WAYLAND_KHR: egl::Enum = 0x31D8;
        let api = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required()? };
        let display = unsafe {
            api.get_platform_display(EGL_PLATFORM_WAYLAND_KHR, wl_display, &[egl::ATTRIB_NONE])
                .ok()
                .or_else(|| api.get_display(wl_display))
        }
        .context("no Wayland EGL display")?;
        api.initialize(display)?;
        let init_res = (|| -> Result<(Self, glow::Context)> {
            api.bind_api(egl::OPENGL_API)?;
            let config = api
                .choose_first_config(
                    display,
                    &[
                        egl::SURFACE_TYPE,
                        egl::WINDOW_BIT,
                        egl::RENDERABLE_TYPE,
                        egl::OPENGL_BIT,
                        egl::RED_SIZE,
                        8,
                        egl::GREEN_SIZE,
                        8,
                        egl::BLUE_SIZE,
                        8,
                        egl::NONE,
                    ],
                )?
                .context("no Wayland EGL OpenGL configuration")?;
            let mut this = Self {
                api,
                display,
                config,
                context: None,
                surface: None,
                bind_egl_image: None,
            };
            this.context = Some(this.api.create_context(
                this.display,
                this.config,
                None,
                &[egl::NONE],
            )?);
            this.surface = Some(unsafe {
                this.api.create_window_surface(
                    this.display,
                    this.config,
                    wl_egl_window as egl::NativeWindowType,
                    None,
                )?
            });
            this.make_current()?;
            let _ = this.api.swap_interval(this.display, 0);
            this.bind_egl_image = this
                .api
                .get_proc_address("glEGLImageTargetTexture2DOES")
                .map(|p| unsafe { std::mem::transmute(p) });
            let gl = unsafe {
                glow::Context::from_loader_function(|name| {
                    this.api
                        .get_proc_address(name)
                        .map_or(ptr::null(), |p| p as *const _)
                })
            };
            Ok((this, gl))
        })();
        if init_res.is_err() {
            let _ = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
                .map(|a| a.terminate(display));
        }
        init_res
    }

    pub fn prepare(native: *mut x11_dl::xlib::Display) -> Result<(Self, u64)> {
        let api = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required()? };
        let display = unsafe { api.get_display(native.cast()) }.context("no EGL display")?;
        api.initialize(display)?;
        let result = (|| {
            api.bind_api(egl::OPENGL_API)?;
            let config = api
                .choose_first_config(
                    display,
                    &[
                        egl::SURFACE_TYPE,
                        egl::WINDOW_BIT,
                        egl::RENDERABLE_TYPE,
                        egl::OPENGL_BIT,
                        egl::RED_SIZE,
                        8,
                        egl::GREEN_SIZE,
                        8,
                        egl::BLUE_SIZE,
                        8,
                        egl::NONE,
                    ],
                )?
                .context("no EGL window configuration")?;
            let visual = api.get_config_attrib(display, config, egl::NATIVE_VISUAL_ID)? as u64;
            ensure!(visual != 0, "EGL configuration has no X11 visual");
            Ok((config, visual))
        })();
        match result {
            Ok((config, visual)) => Ok((
                Self {
                    api,
                    display,
                    config,
                    context: None,
                    surface: None,
                    bind_egl_image: None,
                },
                visual,
            )),
            Err(e) => {
                let _ = api.terminate(display);
                Err(e)
            }
        }
    }

    pub fn attach(&mut self, window: u64) -> Result<glow::Context> {
        self.context =
            Some(
                self.api
                    .create_context(self.display, self.config, None, &[egl::NONE])?,
            );
        self.surface = Some(unsafe {
            self.api.create_window_surface(
                self.display,
                self.config,
                window as egl::NativeWindowType,
                None,
            )?
        });
        self.make_current()?;
        self.api.swap_interval(self.display, 0)?;
        self.bind_egl_image = self
            .api
            .get_proc_address("glEGLImageTargetTexture2DOES")
            .map(|p| unsafe { std::mem::transmute(p) });
        Ok(unsafe {
            glow::Context::from_loader_function(|name| {
                self.api
                    .get_proc_address(name)
                    .map_or(ptr::null(), |p| p as *const _)
            })
        })
    }

    pub fn make_current(&self) -> Result<()> {
        Ok(self
            .api
            .make_current(self.display, self.surface, self.surface, self.context)?)
    }

    pub fn swap(&self) -> Result<()> {
        Ok(self
            .api
            .swap_buffers(self.display, self.surface.context("missing EGL surface")?)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn import_plane(
        &self,
        gl: &glow::Context,
        frame: &ffmpeg_next::frame::Video,
        layer_index: usize,
        width: u32,
        height: u32,
        texture: glow::Texture,
        check_error: bool,
    ) -> Result<()> {
        use ffmpeg_next::ffi::AVDRMFrameDescriptor;
        let bind = self
            .bind_egl_image
            .context("GL EGL image binding unavailable")?;
        unsafe {
            let descriptor = (*frame.as_ptr()).data[0].cast::<AVDRMFrameDescriptor>();
            ensure!(!descriptor.is_null(), "missing DMA-BUF descriptor");
            let descriptor = &*descriptor;
            ensure!(
                (1..=4).contains(&descriptor.nb_layers)
                    && layer_index < descriptor.nb_layers as usize,
                "invalid DMA-BUF layer"
            );
            let layer = &descriptor.layers[layer_index];
            ensure!((1..=4).contains(&layer.nb_planes), "invalid DMA-BUF planes");
            let mut attrs = [0usize; 64];
            let mut n = 0usize;
            macro_rules! push_attr {
                ($k:expr, $v:expr) => {{
                    attrs[n] = $k;
                    attrs[n + 1] = $v;
                    n += 2;
                }};
            }
            push_attr!(egl::WIDTH as usize, width as usize);
            push_attr!(egl::HEIGHT as usize, height as usize);
            push_attr!(0x3271, layer.format as usize);
            for (index, plane) in layer.planes[..layer.nb_planes as usize].iter().enumerate() {
                ensure!(
                    (0..descriptor.nb_objects).contains(&plane.object_index)
                        && descriptor.nb_objects <= 4,
                    "invalid DMA-BUF object"
                );
                let object = &descriptor.objects[plane.object_index as usize];
                ensure!(
                    object.fd >= 0 && plane.pitch > 0 && plane.offset >= 0,
                    "invalid DMA-BUF plane bounds"
                );
                let key = [0x3272, 0x3275, 0x3278, 0x3440][index];
                push_attr!(key, object.fd as usize);
                push_attr!(key + 1, plane.offset as usize);
                push_attr!(key + 2, plane.pitch as usize);
                if object.format_modifier != 0x00ff_ffff_ffff_ffff {
                    let key = 0x3443 + index * 2;
                    push_attr!(key, object.format_modifier as u32 as usize);
                    push_attr!(key + 1, (object.format_modifier >> 32) as u32 as usize);
                }
            }
            attrs[n] = egl::ATTRIB_NONE;
            n += 1;
            let image = self.api.create_image(
                self.display,
                egl::Context::from_ptr(ptr::null_mut()),
                0x3270,
                egl::ClientBuffer::from_ptr(ptr::null_mut()),
                &attrs[..n],
            )?;
            let result = (|| {
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                bind(glow::TEXTURE_2D, image.as_ptr());
                if check_error {
                    let error = gl.get_error();
                    ensure!(
                        error == glow::NO_ERROR,
                        "GL DMA-BUF import error {error:#x}"
                    );
                }
                Ok(())
            })();
            self.api.destroy_image(self.display, image)?;
            result
        }
    }
}

impl Drop for Egl {
    fn drop(&mut self) {
        let _ = self.api.make_current(self.display, None, None, None);
        if let Some(surface) = self.surface.take() {
            let _ = self.api.destroy_surface(self.display, surface);
        }
        if let Some(context) = self.context.take() {
            let _ = self.api.destroy_context(self.display, context);
        }
        let _ = self.api.terminate(self.display);
    }
}

pub fn export_frame(frame: &ffmpeg_next::frame::Video) -> Result<ffmpeg_next::frame::Video> {
    use ffmpeg_next::{ffi, format::Pixel, frame::Video};
    let mut mapped = Video::empty();
    mapped.set_format(Pixel::DRM_PRIME);
    let status = unsafe {
        ffi::av_hwframe_map(
            mapped.as_mut_ptr(),
            frame.as_ptr(),
            ffi::AV_HWFRAME_MAP_READ as i32 | ffi::AV_HWFRAME_MAP_DIRECT as i32,
        )
    };
    ensure!(
        status >= 0,
        "DMA-BUF export: {}",
        ffmpeg_next::Error::from(status)
    );
    mapped.set_width(frame.width());
    mapped.set_height(frame.height());
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dmabuf_attr_buffer_fits_four_planes_with_modifiers() {
        // 3 header pairs (width, height, format) + up to 4 planes * 5 pairs (fd, offset, pitch, mod_lo, mod_hi) + terminator.
        let max_needed = 3 * 2 + 4 * 5 * 2 + 1;
        assert_eq!(max_needed, 47);
        assert!(max_needed <= 64);
    }
}
