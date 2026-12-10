use anyhow::{Result, ensure};
use ffmpeg_next::{ffi, format::Pixel, frame::Video};
use glow::HasContext;

pub struct Capture {
    cuda: Option<crate::cuda_gl::CaptureTexture>,
    textures: Vec<glow::Texture>,
    framebuffers: Vec<glow::Framebuffer>,
    program: Option<glow::Program>,
    vao: Option<glow::VertexArray>,
    gl: glow::Context,
    egl: crate::graphics::Egl,
    _display: crate::x11::Display,
    width: u32,
    height: u32,
}

impl Capture {
    pub unsafe fn new(device: *mut ffi::AVBufferRef, width: u32, height: u32) -> Result<Self> {
        let display = crate::x11::Display::open()?;
        let (egl, gl) = crate::graphics::Egl::offscreen(display.raw)?;
        ensure!(
            unsafe { gl.get_parameter_string(glow::VENDOR) }
                .to_lowercase()
                .contains("nvidia"),
            "CUDA capture requires an NVIDIA X11 renderer"
        );
        let mut result = Self {
            cuda: None,
            textures: Vec::new(),
            framebuffers: Vec::new(),
            program: None,
            vao: None,
            gl,
            egl,
            _display: display,
            width,
            height,
        };
        unsafe {
            let gl = &result.gl;
            result.program = Some(program(gl)?);
            result.vao = Some(gl.create_vertex_array().map_err(anyhow::Error::msg)?);
            for _ in 0..2 {
                let texture = gl.create_texture().map_err(anyhow::Error::msg)?;
                result.textures.push(texture);
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::NEAREST as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::NEAREST as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );
            }
            result
                .framebuffers
                .push(gl.create_framebuffer().map_err(anyhow::Error::msg)?);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                width as i32,
                height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            result.cuda = Some(crate::cuda_gl::CaptureTexture::new(
                device,
                result.textures[1],
                width,
                height,
            )?);
        }
        Ok(result)
    }
    pub fn copy(&mut self, input: &Video, output: &mut Video) -> Result<()> {
        ensure!(
            input.format() == Pixel::DRM_PRIME
                && input.width() == self.width
                && input.height() == self.height,
            "incompatible DMA-BUF capture frame"
        );
        self.egl.make_current()?;
        unsafe {
            self.egl.import_plane(
                &self.gl,
                input,
                0,
                self.width,
                self.height,
                self.textures[0],
            )?;
            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(self.framebuffers[0]));
            self.gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(self.textures[1]),
                0,
            );
            ensure!(
                self.gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE,
                "incomplete CUDA capture framebuffer"
            );
            self.gl
                .viewport(0, 0, self.width as i32, self.height as i32);
            self.gl.use_program(self.program);
            self.gl.bind_vertex_array(self.vao);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.textures[0]));
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
            // Finish all reads before the X11 snapshot lease can return to its pool.
            self.gl.finish();
            ensure!(
                self.gl.get_error() == glow::NO_ERROR,
                "CUDA capture GL copy failed"
            );
        }
        self.cuda.as_mut().unwrap().copy_to(output)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.egl.make_current();
        unsafe {
            self.gl.finish();
            self.cuda = None;
            if let Some(program) = self.program {
                self.gl.delete_program(program);
            }
            if let Some(vao) = self.vao {
                self.gl.delete_vertex_array(vao);
            }
            for fbo in &self.framebuffers {
                self.gl.delete_framebuffer(*fbo);
            }
            for texture in &self.textures {
                self.gl.delete_texture(*texture);
            }
        }
    }
}

fn program(gl: &glow::Context) -> Result<glow::Program> {
    unsafe {
        let program = gl.create_program().map_err(anyhow::Error::msg)?;
        let mut shaders = Vec::new();
        let result = (|| -> Result<()> {
            for (kind, source) in [
                (
                    glow::VERTEX_SHADER,
                    "#version 330 core\nout vec2 uv; void main() { vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2); uv = p; gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0); }",
                ),
                (
                    glow::FRAGMENT_SHADER,
                    "#version 330 core\nuniform sampler2D image; in vec2 uv; out vec4 color; void main() { color = texture(image, uv); }",
                ),
            ] {
                let shader = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                shaders.push(shader);
                gl.shader_source(shader, source);
                gl.compile_shader(shader);
                ensure!(
                    gl.get_shader_compile_status(shader),
                    "capture shader: {}",
                    gl.get_shader_info_log(shader)
                );
                gl.attach_shader(program, shader);
            }
            gl.link_program(program);
            ensure!(
                gl.get_program_link_status(program),
                "capture program: {}",
                gl.get_program_info_log(program)
            );
            Ok(())
        })();
        for shader in shaders {
            gl.delete_shader(shader);
        }
        if let Err(e) = result {
            gl.delete_program(program);
            return Err(e);
        }
        Ok(program)
    }
}
