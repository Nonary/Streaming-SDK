//! NVIDIA GL color conversion follows the independent luma and chroma
//! viewports in Canary's Linux CUDA capture path.

use super::*;

#[path = "nvenc/hdr.rs"]
mod hdr;
#[path = "nvenc/pq_upload.rs"]
mod pq_upload;

const GL_LINEAR: i32 = 0x2601;
const GL_CLAMP_TO_EDGE: i32 = 0x812f;
const GL_COLOR: u32 = 0x1800;
const GL_CONTEXT_LOST: u32 = 0x0507;
const GL_RGB: u32 = 0x1907;
const GL_R16: u32 = 0x822a;
const GL_RG16: u32 = 0x822c;
const GL_RGB16: i32 = 0x8054;

functions!(PlaneGl {
    clear: "glClearBufferfv"(u32, i32, *const f32) -> (),
    pixel_store: "glPixelStorei"(u32, i32) -> (),
    storage: "glTexStorage2D"(u32, i32, u32, i32, i32) -> (),
    uniform_float: "glUniform1f"(i32, f32) -> (),
    uniform_vec4: "glUniform4fv"(i32, i32, *const f32) -> (),
    gen_vao: "glGenVertexArrays"(i32, *mut u32) -> (),
    bind_vao: "glBindVertexArray"(u32) -> (),
    delete_vao: "glDeleteVertexArrays"(i32, *const u32) -> (),
});

// SPDX-License-Identifier: GPL-3.0-or-later
// Color sampling from Canary b8e976613424391de207a79cc8dc6685f312682f,
// src_assets/linux/assets/shaders/opengl/{Scene.vert,ConvertY.frag,ConvertUV.*}.
const LUMA_VERTEX: &CStr = c"#version 300 es
    precision mediump float;
    out vec2 tex;
    void main() {
        float x = float(gl_VertexID >> 1);
        float y = float(gl_VertexID & 1);
        gl_Position = vec4(x * 4.0 - 1.0, y * 4.0 - 1.0, 0.0, 1.0);
        tex = vec2(x * 2.0, y * 2.0);
    }";

const CHROMA_VERTEX: &CStr = c"#version 300 es
    precision mediump float;
    uniform float width_i;
    out vec3 uuv;
    void main() {
        float x = float(gl_VertexID >> 1);
        float y = float(gl_VertexID & 1);
        gl_Position = vec4(x * 4.0 - 1.0, y * 4.0 - 1.0, 0.0, 1.0);
        uuv = vec3(x * 2.0 - width_i, x * 2.0, y * 2.0);
    }";

const EXTERNAL_SAMPLER: &str = "#version 300 es
    #extension GL_OES_EGL_image_external_essl3 : require
    uniform highp samplerExternalOES image;";
const PACKED_SAMPLER: &str = "#version 300 es
    uniform highp sampler2D image;";
const FRAGMENT_COMMON: &str = "
    precision highp float;
    uniform sampler2D output_lut;
    float coordinate(float value) {
        float size = float(textureSize(output_lut, 0).x);
        return (clamp(value, 0.0, 1.0) * (size - 1.0) + 0.5) / size;
    }
    vec3 sample_rgb(vec2 position) {
        vec3 rgb = texture(image, position).rgb;
        return vec3(texture(output_lut, vec2(coordinate(rgb.r), 0.5)).r,
                    texture(output_lut, vec2(coordinate(rgb.g), 0.5)).g,
                    texture(output_lut, vec2(coordinate(rgb.b), 0.5)).b);
    }";

const LUMA_FRAGMENT: &str = "
    uniform vec4 coefficients[1];
    in vec2 tex;
    layout(location = 0) out float color;
    void main() {
        color = dot(coefficients[0].xyz, sample_rgb(tex)) + coefficients[0].w;
    }";

const CHROMA_FRAGMENT: &str = "
    uniform vec4 coefficients[2];
    in vec3 uuv;
    layout(location = 0) out vec2 color;
    void main() {
        vec3 rgb = (sample_rgb(uuv.xz) + sample_rgb(uuv.yz)) * 0.5;
        color = vec2(dot(coefficients[0].xyz, rgb) + coefficients[0].w,
                     dot(coefficients[1].xyz, rgb) + coefficients[1].w);
    }";

struct Texture {
    name: u32,
    delete: unsafe extern "C" fn(i32, *const u32),
}

impl Texture {
    fn new(gl: &Gl) -> Self {
        let mut name = 0;
        // SAFETY: The renderer's context is current on this thread.
        unsafe { (gl.gen_textures)(1, &mut name) };
        Self {
            name,
            delete: gl.delete_textures,
        }
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        // SAFETY: The creating context remains current until the caller retires the draw.
        unsafe { (self.delete)(1, &self.name) };
    }
}

struct Program {
    name: u32,
    delete: unsafe extern "C" fn(u32),
    matrix: i32,
    width: i32,
}

impl Program {
    fn new(
        ext: &ExternalGl,
        vertex: &CStr,
        fragment: &str,
        sampler: &str,
        chroma: bool,
    ) -> EncoderResult<Self> {
        let fragment = CString::new(format!("{sampler}{FRAGMENT_COMMON}\n{fragment}"))
            .expect("fixed NVIDIA shader contains no NUL");
        let mut program = Self::link(ext, vertex, &fragment)?;
        // SAFETY: The shader has linked in the caller's active context.
        unsafe {
            program.matrix = (ext.uniform_location)(program.name, c"coefficients[0]".as_ptr());
            program.width = (ext.uniform_location)(program.name, c"width_i".as_ptr());
            let input = (ext.uniform_location)(program.name, c"image".as_ptr());
            let lut = (ext.uniform_location)(program.name, c"output_lut".as_ptr());
            if program.matrix < 0 || input < 0 || lut < 0 || (chroma && program.width < 0) {
                return Err(unsupported(
                    "OpenGL could not bind NVENC P010 color uniforms",
                ));
            }
            (ext.use_program)(program.name);
            (ext.uniform_int)(input, 0);
            (ext.uniform_int)(lut, 1);
        }
        Ok(program)
    }

    fn link(ext: &ExternalGl, vertex: &CStr, fragment: &CStr) -> EncoderResult<Self> {
        // SAFETY: This code uses static shader sources and a private current context.
        unsafe {
            let program = Self {
                name: (ext.create_program)(),
                delete: ext.delete_program,
                matrix: -1,
                width: -1,
            };
            if program.name == 0 {
                return Err(unsupported(
                    "OpenGL could not create the NVENC P010 conversion program",
                ));
            }
            for (stage, source) in [(0x8b31, vertex), (0x8b30, fragment)] {
                let shader = (ext.create_shader)(stage);
                (ext.shader_source)(shader, 1, &source.as_ptr(), std::ptr::null());
                (ext.compile_shader)(shader);
                let mut compiled = 0;
                (ext.shader_status)(shader, 0x8b81, &mut compiled);
                if compiled != 0 {
                    (ext.attach_shader)(program.name, shader);
                }
                (ext.delete_shader)(shader);
                if compiled == 0 {
                    return Err(unsupported(
                        "OpenGL could not compile an NVENC P010 color shader",
                    ));
                }
            }
            (ext.link_program)(program.name);
            let mut linked = 0;
            (ext.program_status)(program.name, 0x8b82, &mut linked);
            if linked == 0 {
                return Err(unsupported(
                    "OpenGL could not link an NVENC P010 color shader",
                ));
            }
            Ok(program)
        }
    }

    fn planes(ext: &ExternalGl, sampler: &str) -> EncoderResult<[Self; 2]> {
        Ok([
            Self::new(ext, LUMA_VERTEX, LUMA_FRAGMENT, sampler, false)?,
            Self::new(ext, CHROMA_VERTEX, CHROMA_FRAGMENT, sampler, true)?,
        ])
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        // SAFETY: The owning context is current.
        unsafe { (self.delete)(self.name) };
    }
}

pub(super) struct Renderer {
    gl: Gl,
    ext: ExternalGl,
    plane: PlaneGl,
    programs: [Program; 2],
    packed_programs: Option<[Program; 2]>,
    preprocess: Option<hdr::Preprocess>,
    upload: Option<pq_upload::PqUpload>,
    targets: [RenderedTexture; 2],
    lut: Texture,
    uploaded: Option<Option<GammaLut>>,
    vao: u32,
    extent: [u32; 2],
}

impl Renderer {
    fn open(get: GetProcAddress, extent: [u32; 2]) -> EncoderResult<Self> {
        // SAFETY: The reader makes its desktop OpenGL context current first.
        unsafe {
            let gl = Gl::load(get)?;
            let ext = ExternalGl::load(get)?;
            let plane = PlaneGl::load(get)?;
            let programs = Program::planes(&ext, EXTERNAL_SAMPLER)?;
            let [width, height] = extent.map(|s| s as i32);
            let targets = [
                Self::target(&gl, &plane, [width, height], GL_R16)?,
                Self::target(&gl, &plane, [width / 2, height / 2], GL_RG16)?,
            ];
            let lut = Texture::new(&gl);
            let mut vao = 0;
            (plane.gen_vao)(1, &mut vao);
            let renderer = Self {
                gl,
                ext,
                plane,
                programs,
                packed_programs: None,
                preprocess: None,
                upload: None,
                targets,
                lut,
                uploaded: None,
                vao,
                extent,
            };
            if vao == 0 || (renderer.gl.error)() != 0 {
                return Err(unsupported(
                    "OpenGL could not allocate the NVENC P010 renderer",
                ));
            }
            Ok(renderer)
        }
    }

    unsafe fn target(
        gl: &Gl,
        plane: &PlaneGl,
        dimensions: [i32; 2],
        internal: u32,
    ) -> EncoderResult<RenderedTexture> {
        let mut target = RenderedTexture {
            name: 0,
            framebuffer: 0,
            dimensions,
            format: internal as i32,
            delete_texture: gl.delete_textures,
            delete_framebuffer: gl.delete_framebuffers,
        };
        // SAFETY: Allocate and bind textures owned by the current OpenGL context.
        unsafe {
            (gl.gen_textures)(1, &mut target.name);
            (gl.gen_framebuffers)(1, &mut target.framebuffer);
            (gl.bind_texture)(GL_TEXTURE_2D, target.name);
            (plane.storage)(GL_TEXTURE_2D, 1, internal, dimensions[0], dimensions[1]);
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, target.framebuffer);
            (gl.attach)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                target.name,
                0,
            );
            if (gl.framebuffer_status)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE
                || (gl.error)() != 0
            {
                return Err(unsupported(
                    "OpenGL does not support a writable NVENC P010 plane",
                ));
            }
        }
        Ok(target)
    }

    unsafe fn configure_sampling(&self, target: u32) {
        // SAFETY: The caller binds a live 2D or external texture on this context.
        unsafe {
            for parameter in [0x2800, 0x2801] {
                (self.ext.tex_parameter)(target, parameter, GL_LINEAR);
            }
            for parameter in [0x2802, 0x2803] {
                (self.ext.tex_parameter)(target, parameter, GL_CLAMP_TO_EDGE);
            }
        }
    }

    fn bind_lut(&mut self, lut: Option<&GammaLut>) -> EncoderResult<()> {
        // SAFETY: Current GL context owns the lut; the SDK bounds all tables.
        unsafe {
            (self.ext.active_texture)(GL_TEXTURE1);
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.lut.name);
            self.configure_sampling(GL_TEXTURE_2D);
            if self.uploaded.as_ref().map(Option::as_ref) != Some(lut) {
                let identity = [[0; 3], [u16::MAX; 3]];
                let entries = lut.map_or(&identity[..], GammaLut::entries);
                (self.plane.pixel_store)(0x0cf5, 1); // GL_UNPACK_ALIGNMENT
                (self.ext.tex_image)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGB16,
                    entries.len() as i32,
                    1,
                    0,
                    GL_RGB,
                    GL_UNSIGNED_SHORT,
                    entries.as_ptr().cast(),
                );
                let error = (self.gl.error)();
                if error != 0 {
                    self.uploaded = None;
                    (self.ext.active_texture)(GL_TEXTURE0);
                    return Err(color_error(
                        error,
                        "OpenGL could not upload the NVENC RGB16 gamma table",
                    ));
                }
                self.uploaded = Some(lut.cloned());
            }
            (self.ext.active_texture)(GL_TEXTURE0);
        }
        Ok(())
    }

    fn alias(&self, image: Handle) -> EncoderResult<Texture> {
        let source = Texture::new(&self.gl);
        // SAFETY: The alias borrows the acquire-fenced EGL image owned by GpuImage.
        unsafe {
            (self.ext.active_texture)(GL_TEXTURE0);
            (self.gl.bind_texture)(GL_TEXTURE_EXTERNAL_OES, source.name);
            (self.gl.image_target)(GL_TEXTURE_EXTERNAL_OES, image);
            self.configure_sampling(GL_TEXTURE_EXTERNAL_OES);
            let error = (self.gl.error)();
            if error != 0 {
                return Err(color_error(
                    error,
                    "OpenGL could not bind the DMA-BUF as a P010 RGB input",
                ));
            }
        }
        Ok(source)
    }

    fn draw_capture(
        &mut self,
        image: Handle,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
        neutral_white_nits: Option<f32>,
    ) -> EncoderResult<[u32; 2]> {
        let source = self.alias(image)?;
        let result = match neutral_white_nits {
            Some(nits) => self
                .preprocess(frame, Some(nits))
                .and_then(|texture| self.queue_planes(GL_TEXTURE_2D, texture, frame, config, None)),
            None => self.queue_planes(
                GL_TEXTURE_EXTERNAL_OES,
                source.name,
                frame,
                config,
                frame.gamma_lut.as_ref(),
            ),
        };
        self.finish_alias(source, result)
    }

    fn draw_effect_input(&mut self, image: Handle, frame: &DmaBufFrame) -> EncoderResult<u32> {
        let source = self.alias(image)?;
        let result = self.preprocess(frame, None);
        self.finish_alias(source, result)
    }

    fn preprocess(&mut self, frame: &DmaBufFrame, white_nits: Option<f32>) -> EncoderResult<u32> {
        self.bind_lut(frame.gamma_lut.as_ref())?;
        if self.preprocess.is_none() {
            self.preprocess = Some(hdr::Preprocess::open(&self.ext)?);
        }
        // SAFETY: The caller has activated the source alias and private context.
        unsafe { (self.plane.bind_vao)(self.vao) };
        self.preprocess
            .as_mut()
            .expect("HDR preprocessing initialized")
            .render(
                &self.gl,
                &self.ext,
                &self.plane,
                [frame.width as i32, frame.height as i32],
                white_nits,
            )
    }

    fn prepare_upload(&mut self, get: GetProcAddress, frame: &DmaBufFrame) -> EncoderResult<u32> {
        let extent = [frame.width as i32, frame.height as i32];
        if self
            .upload
            .as_ref()
            .is_none_or(|upload| upload.extent() != extent)
        {
            self.upload = Some(pq_upload::PqUpload::open(get, &self.gl, &self.ext, extent)?);
        }
        Ok(self
            .upload
            .as_ref()
            .expect("PQ upload initialized")
            .buffer())
    }

    fn draw_effect_output(
        &mut self,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
    ) -> EncoderResult<[u32; 2]> {
        let upload = self
            .upload
            .as_ref()
            .expect("the caller prepared the PQ upload buffer");
        let texture = upload.texture();
        upload.upload(&self.gl);
        let result = self.queue_planes(GL_TEXTURE_2D, texture, frame, config, None);
        self.settle(result)
    }

    fn queue_planes(
        &mut self,
        target: u32,
        texture: u32,
        frame: &DmaBufFrame,
        config: &EncoderConfig,
        lut: Option<&GammaLut>,
    ) -> EncoderResult<[u32; 2]> {
        let view = nvenc_viewport(
            [frame.width as usize, frame.height as usize],
            [config.width as usize, config.height as usize],
        );
        let width_i = 1.0 / view.width as f32;
        let chroma = view.chroma();
        let matrix = canary_p010_matrix(config.color.space, config.color.range);
        self.bind_lut(lut)?;
        let programs = if target == GL_TEXTURE_2D {
            if self.packed_programs.is_none() {
                self.packed_programs = Some(Program::planes(&self.ext, PACKED_SAMPLER)?);
            }
            self.packed_programs
                .as_ref()
                .expect("packed PQ shaders initialized")
        } else {
            &self.programs
        };
        // SAFETY: The owner retains the live input and both output planes until settle.
        unsafe {
            (self.gl.bind_texture)(target, texture);
            (self.plane.bind_vao)(self.vao);
            for (index, view) in [view, chroma].iter().enumerate() {
                let (program, target) = (&programs[index], &self.targets[index]);
                (self.gl.bind_framebuffer)(GL_FRAMEBUFFER, target.framebuffer);
                let fill = if index == 0 { 0.0 } else { 0.5 };
                (self.plane.clear)(GL_COLOR, 0, [fill; 4].as_ptr());
                (self.ext.viewport)(
                    view.left as i32,
                    view.top as i32,
                    view.width as i32,
                    view.height as i32,
                );
                (self.ext.use_program)(program.name);
                let coefficients = if index == 0 {
                    &matrix[..1]
                } else {
                    &matrix[1..]
                };
                (self.plane.uniform_vec4)(
                    program.matrix,
                    coefficients.len() as i32,
                    coefficients.as_ptr().cast(),
                );
                if index != 0 {
                    (self.plane.uniform_float)(program.width, width_i);
                }
                (self.ext.draw)(0x0004, 0, 3); // GL_TRIANGLES
            }
        }
        Ok(self.targets.each_ref().map(|plane| plane.name))
    }

    fn settle<T>(&self, result: EncoderResult<T>) -> EncoderResult<T> {
        // SAFETY: The owner keeps this context and all pending GL reads live.
        let (draw_error, finish_error) = unsafe {
            let draw_error = (self.gl.error)();
            (self.ext.finish)();
            (draw_error, (self.gl.error)())
        };
        if finish_error != 0 {
            return Err(color_error(
                GL_CONTEXT_LOST,
                "OpenGL could not verify retirement of the NVENC P010 source read",
            ));
        }
        if draw_error != 0 {
            return Err(color_error(
                draw_error,
                "OpenGL could not draw the NVENC P010 frame",
            ));
        }
        result
    }

    fn finish_alias<T>(&self, source: Texture, result: EncoderResult<T>) -> EncoderResult<T> {
        let result = self.settle(result);
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == EncoderErrorKind::Interrupted)
        {
            std::mem::forget(source);
        }
        result
    }
}

fn color_error(code: u32, message: &'static str) -> EncoderError {
    if code == GL_CONTEXT_LOST {
        EncoderError::new(EncoderErrorKind::Interrupted, message)
    } else {
        unsupported(message)
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // SAFETY: The FrameReader made this renderer's GL context current.
        unsafe { (self.plane.delete_vao)(1, &self.vao) };
    }
}

impl GpuImage<'_, '_> {
    /// Draw the fitted capture into native P010 planes. The names stay current
    /// and live until this source guard and the CUDA callback have settled.
    pub(crate) fn render_nvenc_p010(
        &mut self,
        config: &EncoderConfig,
        neutral_white_nits: Option<f32>,
    ) -> EncoderResult<[u32; 2]> {
        let (renderer, frame, image) = self.p010_renderer(config)?;
        renderer.draw_capture(image, frame, config, neutral_white_nits)
    }

    pub(crate) fn prepare_nvenc_p010_effect(
        &mut self,
        config: &EncoderConfig,
    ) -> EncoderResult<(u32, u32)> {
        let get_proc = self.reader.get_proc;
        let (renderer, frame, image) = self.p010_renderer(config)?;
        let upload = renderer.prepare_upload(get_proc, frame)?;
        let calibrated = renderer.draw_effect_input(image, frame)?;
        Ok((calibrated, upload))
    }

    pub(crate) fn render_nvenc_p010_effect(
        &mut self,
        config: &EncoderConfig,
    ) -> EncoderResult<[u32; 2]> {
        let (renderer, frame, _) = self.p010_renderer(config)?;
        renderer.draw_effect_output(frame, config)
    }

    fn p010_renderer(
        &mut self,
        config: &EncoderConfig,
    ) -> EncoderResult<(&mut Renderer, &DmaBufFrame, Handle)> {
        checked_pixels(self.frame.width, self.frame.height)?;
        checked_pixels(config.width, config.height)?;
        if !config.width.is_multiple_of(2) || !config.height.is_multiple_of(2) {
            return Err(invalid(
                "The OpenGL P010 converter requires even dimensions",
            ));
        }
        if !self.reader.make_current() {
            return Err(unsupported(
                "EGL could not activate the NVENC P010 rendering context",
            ));
        }
        self.active = true;
        let extent = [config.width, config.height];
        if self
            .reader
            .nvenc_p010
            .as_ref()
            .is_none_or(|renderer| renderer.extent != extent)
        {
            self.reader.nvenc_p010 = Some(Renderer::open(self.reader.get_proc, extent)?);
        }
        Ok((
            self.reader
                .nvenc_p010
                .as_mut()
                .expect("renderer initialized"),
            self.frame,
            self.image,
        ))
    }
}
