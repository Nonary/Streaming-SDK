//! Render a calibrated DMA-BUF into the encoder's own VA surface. The
//! source and destination EGL aliases are leased through verified GLES work.

use super::*;
use std::ffi::CString;

functions!(VaGl {
    uniform_2f: "glUniform2f"(i32, f32, f32) -> (),
    uniform_4i: "glUniform4i"(i32, i32, i32, i32, i32) -> (),
});

const VERTEX: &CStr = c"#version 300 es
    void main() {
        vec2 pos = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
        gl_Position = vec4(2.0 * pos - 1.0, 0.0, 1.0);
    }";

const COLOR_FRAGMENT: &str = r#"
    uniform samplerExternalOES image;
    uniform ivec4 region;
    uniform vec2 coefficients;
    uniform vec2 y_codes;
    uniform vec2 uv_codes;
    uniform int plane;
    uniform int ten_bit;
    out vec4 pixel;

    vec3 rgb_at(ivec2 point) {
        ivec2 fitted = point - region.xy;
        if (any(lessThan(fitted, ivec2(0))) ||
            any(greaterThanEqual(fitted, region.zw)))
            return vec3(0.0);
        vec2 uv = (vec2(fitted) + 0.5) / vec2(region.zw);
        return apply_output_gamma(texture(image, uv).rgb);
    }

    float y_at(vec3 rgb) {
        return dot(vec3(coefficients.x, 1.0 - coefficients.x - coefficients.y,
                        coefficients.y), rgb);
    }

    float normalized_code(float code) {
        if (ten_bit != 0)
            return roundEven(clamp(code, 0.0, 1023.0)) * (64.0 / 65535.0);
        return roundEven(clamp(code, 0.0, 255.0)) / 255.0;
    }

    void main() {
        ivec2 position = ivec2(gl_FragCoord.xy);
        if (plane == 0) {
            float code = y_at(rgb_at(position)) * y_codes.y + y_codes.x;
            pixel = vec4(normalized_code(code), 0.0, 0.0, 1.0);
        } else {
            ivec2 origin = position * 2;
            vec3 rgb = (rgb_at(origin) + rgb_at(origin + ivec2(1, 0)) +
                        rgb_at(origin + ivec2(0, 1)) + rgb_at(origin + ivec2(1, 1))) * 0.25;
            float y = y_at(rgb);
            vec2 uv = (rgb.br - vec2(y)) / (2.0 * (1.0 - coefficients.yx));
            uv = uv * uv_codes.y + uv_codes.x;
            pixel = vec4(normalized_code(uv.x), normalized_code(uv.y), 0.0, 1.0);
        }
    }"#;

pub(super) struct VaapiGammaProgram {
    gl: VaGl,
    name: u32,
    delete: unsafe extern "C" fn(u32),
    uniforms: [i32; 8],
}

impl Drop for VaapiGammaProgram {
    fn drop(&mut self) {
        // SAFETY: The caller activates the owning GLES context before drop.
        unsafe { (self.delete)(self.name) };
    }
}

impl VaapiGammaProgram {
    fn open(get_proc: GetProcAddress, ext: &ExternalGl) -> EncoderResult<Self> {
        let fragment = CString::new(format!(
            "#version 300 es\n#extension GL_OES_EGL_image_external_essl3 : require\n\
             precision highp float;\nprecision highp int;\n{}\n{COLOR_FRAGMENT}",
            super::gamma_shader::SOURCE,
        ))
        .map_err(|_| invalid("VA-API shader source contains a NUL byte"))?;
        // SAFETY: Only fixed GLES symbols and trusted shader source are used
        // in the reader's currently active private context.
        unsafe {
            let gl = VaGl::load(get_proc)?;
            let name = (ext.create_program)();
            if name == 0 {
                return Err(unsupported(
                    "GLES could not create the calibrated VA-API program",
                ));
            }
            for (stage, source) in [(0x8b31, VERTEX), (0x8b30, fragment.as_c_str())] {
                let shader = (ext.create_shader)(stage);
                (ext.shader_source)(shader, 1, &source.as_ptr(), std::ptr::null());
                (ext.compile_shader)(shader);
                let mut compiled = 0;
                (ext.shader_status)(shader, 0x8b81, &mut compiled);
                if compiled == 0 {
                    (ext.delete_shader)(shader);
                    (ext.delete_program)(name);
                    return Err(unsupported(
                        "GLES could not compile the calibrated VA-API shader",
                    ));
                }
                (ext.attach_shader)(name, shader);
                (ext.delete_shader)(shader);
            }
            (ext.link_program)(name);
            let mut linked = 0;
            (ext.program_status)(name, 0x8b82, &mut linked);
            let uniforms = [
                c"gamma_rgb",
                c"gamma_size",
                c"region",
                c"coefficients",
                c"y_codes",
                c"uv_codes",
                c"plane",
                c"ten_bit",
            ]
            .map(|uniform| (ext.uniform_location)(name, uniform.as_ptr()));
            if linked == 0 || uniforms.iter().any(|&location| location < 0) {
                (ext.delete_program)(name);
                return Err(unsupported(
                    "GLES could not link the calibrated VA-API shader",
                ));
            }
            Ok(Self {
                gl,
                name,
                delete: ext.delete_program,
                uniforms,
            })
        }
    }
}

struct Images {
    display: Handle,
    destroy: unsafe extern "C" fn(Handle, Handle) -> u32,
    logger: Logger,
    images: [Handle; 3],
}

impl Drop for Images {
    fn drop(&mut self) {
        for image in self
            .images
            .into_iter()
            .rev()
            .filter(|image| !image.is_null())
        {
            // SAFETY: The private draw has settled and the imported views
            // are released while all three DMA-BUF leases remain borrowed.
            if unsafe { (self.destroy)(self.display, image) } == 0 {
                CleanupFailure::new("EGL failed to destroy the imported VA-API image").warn(
                    &self.logger,
                    "VA-API calibration image release failed",
                    "The encoder keeps the operation result and continues cleanup.",
                );
            }
        }
    }
}

fn target_attributes(plane: &DmaBufFrame, modifiers: bool) -> EncoderResult<Vec<i32>> {
    let format = plane.fourcc.to_le_bytes();
    if !matches!(&format, b"R8  " | b"GR88" | b"R16 " | b"GR32")
        || plane.planes.is_empty()
        || plane.planes.len() > 4
        || (plane.modifier != 0 && !modifiers)
    {
        return Err(unsupported(
            "The exported VA-API plane has no writable EGL layout",
        ));
    }
    let scalar = |_| invalid("The exported VA-API plane exceeds EGL integer bounds");
    let mut attributes = vec![
        EGL_WIDTH,
        i32::try_from(plane.width).map_err(scalar)?,
        EGL_HEIGHT,
        i32::try_from(plane.height).map_err(scalar)?,
        EGL_LINUX_DRM_FOURCC_EXT,
        plane.fourcc as i32,
    ];
    for (index, view) in plane.planes.iter().enumerate() {
        let index = index as i32;
        let attribute = |base| {
            if index < 3 {
                base + 3 * index
            } else {
                base + 0x1ce
            }
        };
        attributes.extend([
            attribute(EGL_DMA_BUF_PLANE0_FD_EXT),
            view.dma_buf.as_raw_fd(),
            attribute(EGL_DMA_BUF_PLANE0_OFFSET_EXT),
            i32::try_from(view.offset).map_err(scalar)?,
            attribute(EGL_DMA_BUF_PLANE0_PITCH_EXT),
            i32::try_from(view.pitch).map_err(scalar)?,
        ]);
        if modifiers && plane.modifier != DRM_FORMAT_MOD_INVALID {
            attributes.extend([
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT + index * 2,
                plane.modifier as i32,
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT + index * 2,
                (plane.modifier >> 32) as i32,
            ]);
        }
    }
    attributes.push(EGL_NONE);
    Ok(attributes)
}

impl FrameReader {
    pub(crate) fn render_vaapi_gamma(
        &mut self,
        frame: &DmaBufFrame,
        targets: &[DmaBufFrame; 2],
        config: &EncoderConfig,
    ) -> EncoderResult<()> {
        let result = self.render_vaapi_gamma_current(frame, targets, config);
        self.release_current();
        result
    }

    fn render_vaapi_gamma_current(
        &mut self,
        frame: &DmaBufFrame,
        targets: &[DmaBufFrame; 2],
        config: &EncoderConfig,
    ) -> EncoderResult<()> {
        let lut = frame
            .gamma_lut
            .as_ref()
            .ok_or_else(|| invalid("VA-API calibration requires a CRTC gamma LUT"))?;
        let attributes = [
            image_attributes(frame, self.modifiers)?,
            target_attributes(&targets[0], self.modifiers)?,
            target_attributes(&targets[1], self.modifiers)?,
        ];
        for fence in frame
            .planes
            .iter()
            .filter_map(|plane| plane.acquire_fence.as_ref())
        {
            wait_fence(fence.as_fd(), Duration::from_millis(50))?;
        }

        self.external_renderer()?;
        let renderer = self
            .external
            .as_ref()
            .expect("the external GLES renderer is current");
        if self.vaapi_gamma.is_none() {
            self.vaapi_gamma = Some(VaapiGammaProgram::open(self.get_proc, &renderer.ext)?);
        }
        let program = self
            .vaapi_gamma
            .as_ref()
            .expect("the calibrated program was initialized");

        let mut textures = Images {
            display: self.display,
            destroy: self.egl.destroy_image,
            logger: self.logger.clone(),
            images: [null_mut(); 3],
        };
        for (image, attributes) in textures.images.iter_mut().zip(&attributes) {
            // SAFETY: The attributes name the source and two destination
            // leases, which remain valid through this method and image drop.
            *image = unsafe {
                (self.egl.create_image)(
                    self.display,
                    null_mut(),
                    EGL_LINUX_DMA_BUF_EXT,
                    null_mut(),
                    attributes.as_ptr(),
                )
            };
            if image.is_null() {
                return Err(unsupported(
                    "EGL could not import a calibrated VA-API surface",
                ));
            }
        }

        let width = config.width as i32;
        let height = config.height as i32;
        let horizontal = i64::from(frame.width) * i64::from(height);
        let vertical = i64::from(frame.height) * i64::from(width);
        let fit_width = if horizontal < vertical {
            ((horizontal / i64::from(frame.height)) as i32 & !1).max(2)
        } else {
            width
        };
        let fit_height = if horizontal > vertical {
            ((vertical / i64::from(frame.width)) as i32 & !1).max(2)
        } else {
            height
        };
        let (kr, kb) = match config.color.space {
            ColorSpace::Srgb | ColorSpace::Bt709 => (0.2126, 0.0722),
            ColorSpace::Bt601 => (0.299, 0.114),
            ColorSpace::Bt2020 | ColorSpace::Bt2020Pq => (0.2627, 0.0593),
        };
        let ten_bit = config.bit_depth == BitDepth::Ten;
        let (y_offset, y_range, uv_offset, uv_range) = match (config.color.range, ten_bit) {
            (ColorRange::Limited, false) => (16.0, 219.0, 128.0, 224.0),
            (ColorRange::Limited, true) => (64.0, 876.0, 512.0, 896.0),
            (ColorRange::Full, false) => (0.0, 255.0, 128.0, 255.0),
            (ColorRange::Full, true) => (0.0, 1023.0, 512.0, 1023.0),
        };

        // SAFETY: All images and GLES objects belong to this worker. No
        // source or destination may retire before the draw completes.
        unsafe {
            let gl = &renderer.gl;
            let ext = &renderer.ext;
            let gamma_size = renderer.bind_gamma(Some(lut))?;
            let mut names = [0u32; 3];
            let mut framebuffer = 0;
            (gl.gen_textures)(3, names.as_mut_ptr());
            (gl.gen_framebuffers)(1, &mut framebuffer);
            (gl.bind_texture)(GL_TEXTURE_EXTERNAL_OES, names[0]);
            (gl.image_target)(GL_TEXTURE_EXTERNAL_OES, textures.images[0]);
            for parameter in [0x2800, 0x2801] {
                (ext.tex_parameter)(GL_TEXTURE_EXTERNAL_OES, parameter, 0x2601); // GL_LINEAR
            }
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
            (ext.use_program)(program.name);
            let [gamma_rgb, gamma, region, coefficients, y, uv, plane, depth] = program.uniforms;
            (ext.uniform_int)(gamma_rgb, 1);
            (ext.uniform_int)(gamma, gamma_size);
            (program.gl.uniform_4i)(
                region,
                ((width - fit_width) / 2) & !1,
                ((height - fit_height) / 2) & !1,
                fit_width,
                fit_height,
            );
            (program.gl.uniform_2f)(coefficients, kr, kb);
            (program.gl.uniform_2f)(y, y_offset, y_range);
            (program.gl.uniform_2f)(uv, uv_offset, uv_range);
            (ext.uniform_int)(depth, i32::from(ten_bit));

            let mut good = (gl.error)() == 0;
            for index in 0..2 {
                if !good {
                    break;
                }
                let texture = names[index + 1];
                (gl.bind_texture)(GL_TEXTURE_2D, texture);
                (gl.image_target)(GL_TEXTURE_2D, textures.images[index + 1]);
                (gl.attach)(
                    GL_FRAMEBUFFER,
                    GL_COLOR_ATTACHMENT0,
                    GL_TEXTURE_2D,
                    texture,
                    0,
                );
                good = (gl.framebuffer_status)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE
                    && (gl.error)() == 0;
                if good {
                    (ext.viewport)(0, 0, width >> index, height >> index);
                    (ext.uniform_int)(plane, index as i32);
                    (ext.draw)(0x0004, 0, 3); // GL_TRIANGLES
                }
            }
            // This also settles the first draw if the second target failed.
            (ext.finish)();
            good &= (gl.error)() == 0;
            (gl.delete_framebuffers)(1, &framebuffer);
            (gl.delete_textures)(3, names.as_ptr());
            if (gl.error)() != 0 {
                self.warn_cleanup("GLES could not release a calibrated VA-API texture");
            }
            if !good {
                return Err(unsupported(
                    "GLES could not write the calibrated VA-API encoder planes",
                ));
            }
        }
        Ok(())
    }
}
